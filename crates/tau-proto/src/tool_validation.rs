//! Pure validation, repair, and diagnostics for shared tool specifications.
//!
//! These rules follow `SPEC-tau-core-tool-validation`.

use std::cmp::Ordering;
use std::error::Error;
use std::{collections as path_std_collections, fmt};

use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};

use crate::{
    CborValue, ToolExample, ToolExampleSelector, ToolName, ToolSpec, ToolType,
    nearest_name_suggestion,
};

const MAX_DIAGNOSTIC_ITEMS: usize = 16;
const MAX_DIAGNOSTIC_ITEM_CHARS: usize = 40;
const MAX_DIAGNOSTIC_MESSAGE_CHARS: usize = 1024;
const MAX_DIAGNOSTIC_PATH_CHARS: usize = 200;
const MAX_TOOL_EXAMPLES: usize = 32;
const MAX_TOOL_EXAMPLE_ID_CHARS: usize = 64;
const MAX_TOOL_EXAMPLE_TEXT_CHARS: usize = 120;
const MAX_TOOL_EXAMPLE_SELECTOR_PATH: usize = 8;
const MAX_TOOL_EXAMPLE_ARGUMENT_CHARS: usize = 600;
const MAX_TOOL_EXAMPLE_ARGUMENT_NODES: usize = 128;
const MAX_TOOL_EXAMPLE_HINT_CHARS: usize = 1200;
const MAX_REPAIR_TRACE_STEPS: usize = 16;

/// Error returned when a tool call's arguments do not match its JSON schema.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ToolArgumentValidationError {
    path: String,
    message: String,
}

/// Result of conservative schema-guided argument repair.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolArgumentRepair {
    /// Repaired arguments to revalidate before dispatch.
    pub arguments: CborValue,
    /// Bounded typed trace of repairs applied. This is intended for logs and UI
    /// diagnostics, not as a stable machine protocol.
    steps: Vec<ToolArgumentRepairStep>,
    /// Number of additional repair steps omitted from [`Self::steps`].
    omitted_steps: usize,
}

/// One bounded schema-guided argument repair step.
#[derive(Clone, Debug, Eq, PartialEq)]
struct ToolArgumentRepairStep {
    /// Bounded JSON-ish argument path repaired by this step.
    pub path: String,
    /// Semantic repair operation applied at [`Self::path`].
    pub kind: ToolArgumentRepairKind,
}

/// Narrow repair operations Tau may apply after schema validation failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ToolArgumentRepairKind {
    JsonObjectStringToObject,
    JsonArrayStringToArray,
    RemovedOptionalNull,
    ScalarToOneElementArray,
    IntegerStringToInteger,
    BooleanStringToBoolean,
}

impl ToolArgumentRepair {
    /// Renders a compact bounded human-readable summary for logs/UI.
    #[must_use]
    pub fn render_summary(&self) -> String {
        let mut parts = self
            .steps
            .iter()
            .map(ToolArgumentRepairStep::render)
            .collect::<Vec<_>>();
        if self.omitted_steps > 0 {
            parts.push(format!("… and {} more", self.omitted_steps));
        }
        bounded_text(&parts.join("; "), MAX_DIAGNOSTIC_MESSAGE_CHARS)
    }
}

impl ToolArgumentRepairStep {
    fn new(path: &str, kind: ToolArgumentRepairKind) -> Self {
        Self {
            path: bounded_text(path, MAX_DIAGNOSTIC_PATH_CHARS),
            kind,
        }
    }

    fn render(&self) -> String {
        format!("{}: {}", self.path, self.kind.description())
    }
}

impl ToolArgumentRepairKind {
    fn description(self) -> &'static str {
        match self {
            Self::JsonObjectStringToObject => "parsed JSON object string",
            Self::JsonArrayStringToArray => "parsed JSON array string",
            Self::RemovedOptionalNull => "removed null optional field",
            Self::ScalarToOneElementArray => "wrapped scalar in one-element array",
            Self::IntegerStringToInteger => "parsed integer string",
            Self::BooleanStringToBoolean => "parsed boolean string",
        }
    }
}

#[derive(Default)]
struct RepairTrace {
    steps: Vec<ToolArgumentRepairStep>,
    omitted_steps: usize,
}

impl RepairTrace {
    fn push(&mut self, path: &str, kind: ToolArgumentRepairKind) {
        if self.steps.len() < MAX_REPAIR_TRACE_STEPS {
            self.steps.push(ToolArgumentRepairStep::new(path, kind));
        } else {
            self.omitted_steps = self.omitted_steps.saturating_add(1);
        }
    }

    fn is_empty(&self) -> bool {
        self.steps.is_empty() && self.omitted_steps == 0
    }
}

impl ToolArgumentValidationError {
    fn new(path: impl Into<String>, message: impl Into<String>) -> Self {
        let message = message.into();
        Self {
            path: bounded_text(&path.into(), MAX_DIAGNOSTIC_PATH_CHARS),
            message: bounded_text(&message, MAX_DIAGNOSTIC_MESSAGE_CHARS),
        }
    }
}

impl fmt::Display for ToolArgumentValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.path == "$" {
            write!(f, "{}", self.message)
        } else {
            write!(f, "{}: {}", self.path, self.message)
        }
    }
}

impl Error for ToolArgumentValidationError {}

/// A malformed or schema-invalid example attached to a tool declaration.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ToolExampleValidationError {
    /// Name of the tool being declared.
    tool_name: ToolName,
    /// Bounded example ID or a placeholder for a declaration-level violation.
    example_id: String,
    /// Bounded diagnostic explaining why registration rejects the example.
    reason: String,
}

impl fmt::Display for ToolExampleValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            tool_name,
            example_id,
            reason,
        } = self;
        write!(
            f,
            "invalid example `{example_id}` for tool `{tool_name}`: {reason}"
        )
    }
}

impl Error for ToolExampleValidationError {}

impl ToolSpec {
    /// Selects the typed result grant. A tool cannot claim both kinds.
    pub fn provider_media(&self) -> Option<crate::ToolMedia> {
        let tagged = |wanted: &str| self.tags.iter().any(|tag| tag.as_str() == wanted);
        match (
            tagged("provider-content:image"),
            tagged("provider-content:audio"),
        ) {
            (true, false) => Some(crate::ToolMedia::Image),
            (false, true) => Some(crate::ToolMedia::Audio),
            _ => None,
        }
    }

    /// Check whether the top-level schema permits object-shaped arguments.
    /// Individual fields and values still require validation at call time.
    pub fn allows_object_arguments(&self) -> bool {
        let Some(schema) = &self.parameters else {
            return true;
        };
        schema != &serde_json::Value::Bool(false)
            && schema
                .get("type")
                .is_none_or(|ty| schema_type_matches(ty, &CborValue::Map(Vec::new())))
            && schema
                .get("enum")
                .and_then(serde_json::Value::as_array)
                .is_none_or(|values| values.iter().any(serde_json::Value::is_object))
    }
}

/// Validates a model-produced function-tool argument object against the tool's
/// JSON Schema parameters.
///
/// Tau tool schemas intentionally use a small JSON Schema subset: object
/// properties, required fields, closed objects via `additionalProperties:
/// false`, primitive `type`, `enum`, array `items`, and numeric/string/array
/// bounds. Length and item bounds accept nonnegative integral schema numbers,
/// including floating-point spellings such as `1.0` and `-0.0`. Unknown schema
/// keywords are ignored so richer third-party schemas do not become harness
/// errors.
pub fn validate_tool_arguments(
    tool: &ToolSpec,
    arguments: &CborValue,
) -> Result<(), ToolArgumentValidationError> {
    validate_tool_arguments_with_work(tool, arguments, &mut ValidationWork::new(false))
}

/// Validates tool arguments without reflecting supplied values or undeclared
/// keys in the diagnostic.
pub fn validate_tool_arguments_redacted(
    tool: &ToolSpec,
    arguments: &CborValue,
) -> Result<(), ToolArgumentValidationError> {
    validate_tool_arguments_with_work(tool, arguments, &mut ValidationWork::new(true))
}

fn validate_tool_arguments_with_work(
    tool: &ToolSpec,
    arguments: &CborValue,
    work: &mut ValidationWork,
) -> Result<(), ToolArgumentValidationError> {
    if !matches!(tool.tool_type, ToolType::Function) {
        return Ok(());
    }
    let Some(schema) = tool.parameters.as_ref() else {
        return Ok(());
    };
    validate_json_schema_with_work(schema, arguments, "$", work)
}

/// Validate one resolved native action's options with the ordinary tool schema
/// subset, without argument repair.
pub fn validate_argument_schema(
    schema: &serde_json::Value,
    value: &CborValue,
) -> Result<(), ToolArgumentValidationError> {
    validate_json_schema(schema, value, "$")
}

/// Attempts narrow schema-guided repairs for invalid model-produced arguments.
///
/// The conservative repair and mandatory revalidation boundary is recorded in
/// `SPEC-tau-core-tool-validation`.
///
/// This helper does not decide whether repair is allowed for a call. Callers
/// must run normal validation first, invoke repair only after validation
/// failure, and revalidate the returned arguments before dispatch.
///
/// The only repair classes are JSON object strings when the schema demands an
/// object, JSON array strings when the schema demands an array, invalid `null`
/// values on optional known fields, scalar values when the schema demands an
/// array, integer-looking strings when the schema demands an integer, and exact
/// lowercase boolean strings when the schema demands a boolean. Ambiguous
/// schemas and values are left unrepaired.
pub fn repair_tool_arguments(tool: &ToolSpec, arguments: &CborValue) -> Option<ToolArgumentRepair> {
    if !matches!(tool.tool_type, ToolType::Function) {
        return None;
    }
    let schema = tool.parameters.as_ref()?;
    let mut trace = RepairTrace::default();
    let repaired = repair_json_schema(schema, arguments, "$", &mut trace)?;
    if trace.is_empty() || repaired == *arguments {
        None
    } else {
        Some(ToolArgumentRepair {
            arguments: repaired,
            steps: trace.steps,
            omitted_steps: trace.omitted_steps,
        })
    }
}

/// Validates a tool declaration's examples using the same checks as harness
/// registration.
///
/// This does not check live registration state, such as whether a name is
/// already owned.
pub fn validate_tool_examples(tool: &ToolSpec) -> Result<(), ToolExampleValidationError> {
    if tool.examples.len() > MAX_TOOL_EXAMPLES {
        return Err(invalid_example(
            tool,
            "<tool>",
            format!("too many examples; maximum is {MAX_TOOL_EXAMPLES}"),
        ));
    }

    let mut seen_ids = path_std_collections::HashSet::new();
    for example in &tool.examples {
        validate_tool_example(tool, example, &mut seen_ids)?;
    }
    Ok(())
}

fn validate_tool_example(
    tool: &ToolSpec,
    example: &ToolExample,
    seen_ids: &mut std::collections::HashSet<String>,
) -> Result<(), ToolExampleValidationError> {
    if example.id.trim().is_empty() {
        return Err(invalid_example(tool, "<empty>", "id must not be empty"));
    }
    if example.id.chars().count() > MAX_TOOL_EXAMPLE_ID_CHARS {
        return Err(invalid_example(tool, &example.id, "id is too long"));
    }
    if !seen_ids.insert(example.id.clone()) {
        return Err(invalid_example(tool, &example.id, "duplicate id"));
    }
    for (field, value) in [
        ("title", example.title.as_deref()),
        ("note", example.note.as_deref()),
    ] {
        if value.is_some_and(|value| value.chars().count() > MAX_TOOL_EXAMPLE_TEXT_CHARS) {
            return Err(invalid_example(
                tool,
                &example.id,
                format!("{field} is too long"),
            ));
        }
    }
    if let Some(selector) = &example.subcommand {
        validate_tool_example_selector(tool, example, selector)?;
    }
    if !cbor_value_within_budget(
        &example.arguments,
        MAX_TOOL_EXAMPLE_ARGUMENT_CHARS,
        MAX_TOOL_EXAMPLE_ARGUMENT_NODES,
    ) {
        return Err(invalid_example(
            tool,
            &example.id,
            "arguments are too large for a compact example",
        ));
    }
    validate_tool_arguments(tool, &example.arguments)
        .map_err(|error| invalid_example(tool, &example.id, error.to_string()))
}

fn validate_tool_example_selector(
    tool: &ToolSpec,
    example: &ToolExample,
    selector: &ToolExampleSelector,
) -> Result<(), ToolExampleValidationError> {
    if selector.path.is_empty() {
        return Err(invalid_example(
            tool,
            &example.id,
            "subcommand selector path must not be empty",
        ));
    }
    if selector.path.len() > MAX_TOOL_EXAMPLE_SELECTOR_PATH {
        return Err(invalid_example(
            tool,
            &example.id,
            "subcommand selector path is too long",
        ));
    }
    if selector.path.iter().any(|segment| {
        segment.trim().is_empty() || segment.chars().count() > MAX_DIAGNOSTIC_ITEM_CHARS
    }) {
        return Err(invalid_example(
            tool,
            &example.id,
            "subcommand selector path contains an invalid segment",
        ));
    }
    match cbor_path_value(&example.arguments, &selector.path) {
        Some(value) if value == &selector.value => Ok(()),
        Some(_) => Err(invalid_example(
            tool,
            &example.id,
            "subcommand selector value does not match example arguments",
        )),
        None => Err(invalid_example(
            tool,
            &example.id,
            "subcommand selector path is absent from example arguments",
        )),
    }
}

fn invalid_example(
    tool: &ToolSpec,
    example_id: impl Into<String>,
    reason: impl Into<String>,
) -> ToolExampleValidationError {
    ToolExampleValidationError {
        tool_name: tool.name.clone(),
        example_id: bounded_text(&example_id.into(), MAX_TOOL_EXAMPLE_ID_CHARS),
        reason: bounded_text(&reason.into(), MAX_DIAGNOSTIC_MESSAGE_CHARS),
    }
}

/// Selects and renders one compact model-visible repair hint for a failed call.
pub fn tool_example_hint(tool: &ToolSpec, failed_arguments: &CborValue) -> Option<String> {
    let example = select_tool_example(tool, failed_arguments)?;
    let mut hint = String::from("\n\nExample valid call");
    if let Some(title) = example.title.as_deref() {
        hint.push_str(": ");
        hint.push_str(&bounded_text(title, MAX_TOOL_EXAMPLE_TEXT_CHARS));
    }
    hint.push_str(":\n");
    hint.push_str(&bounded_text(
        &render_cbor_json(&example.arguments),
        MAX_TOOL_EXAMPLE_HINT_CHARS / 2,
    ));
    if let Some(note) = example.note.as_deref() {
        hint.push_str("\nNote: ");
        hint.push_str(&bounded_text(note, MAX_TOOL_EXAMPLE_TEXT_CHARS));
    }
    if let Some(allowed) = selector_allowed_values(tool, failed_arguments) {
        hint.push_str("\nSubcommand values include: ");
        hint.push_str(&allowed);
    }
    Some(bounded_text(&hint, MAX_TOOL_EXAMPLE_HINT_CHARS))
}

fn select_tool_example<'a>(
    tool: &'a ToolSpec,
    failed_arguments: &CborValue,
) -> Option<&'a ToolExample> {
    if tool.examples.is_empty() {
        return None;
    }
    let mut examples = tool.examples.iter().collect::<Vec<_>>();
    examples.sort_by(|a, b| a.id.cmp(&b.id));

    let matching_subcommand = examples.iter().copied().find(|example| {
        let Some(selector) = &example.subcommand else {
            return false;
        };
        cbor_path_value(failed_arguments, &selector.path) == Some(&selector.value)
    });
    matching_subcommand
        .or_else(|| {
            examples
                .iter()
                .copied()
                .find(|example| example.subcommand.is_none())
        })
        .or_else(|| examples.first().copied())
}

fn selector_allowed_values(tool: &ToolSpec, failed_arguments: &CborValue) -> Option<String> {
    if tool.examples.iter().any(|example| {
        example.subcommand.as_ref().is_some_and(|selector| {
            cbor_path_value(failed_arguments, &selector.path) == Some(&selector.value)
        })
    }) {
        return None;
    }
    let mut values = tool
        .examples
        .iter()
        .filter_map(|example| example.subcommand.as_ref())
        .map(|selector| short_cbor_value(&selector.value))
        .collect::<Vec<_>>();
    if values.is_empty() {
        None
    } else {
        values.sort();
        values.dedup();
        let total = values.len();
        let values = values.into_iter().take(MAX_DIAGNOSTIC_ITEMS).collect();
        Some(bounded_list(values, total))
    }
}

fn cbor_path_value<'a>(value: &'a CborValue, path: &[String]) -> Option<&'a CborValue> {
    let mut current = value;
    for segment in path {
        let CborValue::Map(entries) = current else {
            return None;
        };
        current = entries.iter().find_map(|(key, value)| match key {
            CborValue::Text(key) if key == segment => Some(value),
            _ => None,
        })?;
    }
    Some(current)
}

fn cbor_value_within_budget(value: &CborValue, char_budget: usize, node_budget: usize) -> bool {
    fn consume(value: &CborValue, chars: &mut usize, nodes: &mut usize) -> bool {
        let Some(remaining_nodes) = nodes.checked_sub(1) else {
            return false;
        };
        *nodes = remaining_nodes;
        match value {
            CborValue::Null => consume_chars(chars, 4),
            CborValue::Bool(value) => consume_chars(chars, if *value { 4 } else { 5 }),
            CborValue::Integer(value) => {
                let value: i128 = (*value).into();
                consume_chars(chars, value.to_string().len())
            }
            CborValue::Float(value) => consume_chars(chars, value.to_string().len()),
            CborValue::Text(value) => consume_bounded_text(chars, value),
            CborValue::Bytes(bytes) => consume_chars(chars, bytes.len().min(*chars + 1)),
            CborValue::Array(values) => values.iter().all(|value| consume(value, chars, nodes)),
            CborValue::Map(entries) => entries
                .iter()
                .all(|(key, value)| consume(key, chars, nodes) && consume(value, chars, nodes)),
            CborValue::Tag(_, value) => consume(value, chars, nodes),
            _ => false,
        }
    }

    fn consume_chars(remaining: &mut usize, len: usize) -> bool {
        let Some(next) = remaining.checked_sub(len) else {
            return false;
        };
        *remaining = next;
        true
    }

    fn consume_bounded_text(remaining: &mut usize, value: &str) -> bool {
        let len = value.chars().take(*remaining + 1).count();
        consume_chars(remaining, len)
    }

    let mut chars = char_budget;
    let mut nodes = node_budget;
    consume(value, &mut chars, &mut nodes)
}

fn render_cbor_json(value: &CborValue) -> String {
    serde_json::to_string(&cbor_to_json_value(value)).unwrap_or_else(|_| format!("{value:?}"))
}

fn cbor_to_json_value(value: &CborValue) -> serde_json::Value {
    match value {
        CborValue::Null => serde_json::Value::Null,
        CborValue::Bool(value) => serde_json::Value::Bool(*value),
        CborValue::Integer(value) => {
            let value: i128 = (*value).into();
            if let Ok(value) = i64::try_from(value) {
                serde_json::Value::Number(value.into())
            } else if let Ok(value) = u64::try_from(value) {
                serde_json::Value::Number(value.into())
            } else {
                serde_json::Value::String(value.to_string())
            }
        }
        CborValue::Float(value) => serde_json::Number::from_f64(*value)
            .map_or(serde_json::Value::Null, serde_json::Value::Number),
        CborValue::Text(value) => serde_json::Value::String(value.clone()),
        CborValue::Array(values) => {
            serde_json::Value::Array(values.iter().map(cbor_to_json_value).collect())
        }
        CborValue::Map(entries) => serde_json::Value::Object(
            entries
                .iter()
                .filter_map(|(key, value)| match key {
                    CborValue::Text(key) => Some((key.clone(), cbor_to_json_value(value))),
                    _ => None,
                })
                .collect(),
        ),
        CborValue::Tag(_, value) => cbor_to_json_value(value),
        _ => serde_json::Value::Null,
    }
}

fn repair_json_schema(
    schema: &serde_json::Value,
    value: &CborValue,
    path: &str,
    trace: &mut RepairTrace,
) -> Option<CborValue> {
    let schema = schema.as_object()?;

    if schema_demands_type(schema.get("type"), "object")
        && let CborValue::Text(text) = value
        && let Some(parsed) = parse_json_text_as(text, JsonTextKind::Object)
    {
        trace.push(path, ToolArgumentRepairKind::JsonObjectStringToObject);
        return Some(parsed);
    }

    if schema_demands_type(schema.get("type"), "array") {
        if let CborValue::Text(text) = value
            && let Some(parsed) = parse_json_text_as(text, JsonTextKind::Array)
        {
            trace.push(path, ToolArgumentRepairKind::JsonArrayStringToArray);
            return Some(parsed);
        }
        if let CborValue::Text(text) = value
            && text.trim_start().starts_with('[')
        {
            return None;
        }
        if is_scalar_cbor(value) {
            let item_schema = schema.get("items");
            let item = item_schema
                .and_then(|item_schema| {
                    repair_json_schema(item_schema, value, &format!("{path}[0]"), trace)
                })
                .unwrap_or_else(|| value.clone());
            trace.push(path, ToolArgumentRepairKind::ScalarToOneElementArray);
            return Some(CborValue::Array(vec![item]));
        }
    }

    if schema_demands_type(schema.get("type"), "integer")
        && let CborValue::Text(text) = value
        && let Some(integer) = parse_integer_text(text)
    {
        trace.push(path, ToolArgumentRepairKind::IntegerStringToInteger);
        return Some(CborValue::Integer(integer.into()));
    }

    if schema_demands_type(schema.get("type"), "boolean")
        && let CborValue::Text(text) = value
        && let Some(boolean) = parse_boolean_text(text)
    {
        trace.push(path, ToolArgumentRepairKind::BooleanStringToBoolean);
        return Some(CborValue::Bool(boolean));
    }

    match value {
        CborValue::Map(entries) => repair_object_schema(schema, entries, path, trace),
        CborValue::Array(values) => repair_array_items(schema, values, path, trace),
        _ => None,
    }
}

fn repair_object_schema(
    schema: &serde_json::Map<String, serde_json::Value>,
    entries: &[(CborValue, CborValue)],
    path: &str,
    trace: &mut RepairTrace,
) -> Option<CborValue> {
    let properties = schema
        .get("properties")
        .and_then(serde_json::Value::as_object)?;
    let required = schema
        .get("required")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .collect::<std::collections::HashSet<_>>();

    let mut changed = false;
    let mut repaired_entries = Vec::with_capacity(entries.len());
    for (key, value) in entries {
        let Some(field_name) = cbor_text_key(key) else {
            repaired_entries.push((key.clone(), value.clone()));
            continue;
        };
        let Some(field_schema) = properties.get(field_name) else {
            repaired_entries.push((key.clone(), value.clone()));
            continue;
        };
        let field_path = child_path(path, field_name);
        if matches!(value, CborValue::Null)
            && !required.contains(field_name)
            && validate_json_schema(field_schema, value, &field_path).is_err()
        {
            trace.push(&field_path, ToolArgumentRepairKind::RemovedOptionalNull);
            changed = true;
            continue;
        }
        if let Some(repaired_value) = repair_json_schema(field_schema, value, &field_path, trace) {
            repaired_entries.push((key.clone(), repaired_value));
            changed = true;
        } else {
            repaired_entries.push((key.clone(), value.clone()));
        }
    }

    changed.then_some(CborValue::Map(repaired_entries))
}

fn repair_array_items(
    schema: &serde_json::Map<String, serde_json::Value>,
    values: &[CborValue],
    path: &str,
    trace: &mut RepairTrace,
) -> Option<CborValue> {
    let item_schema = schema.get("items")?;
    let mut changed = false;
    let mut repaired_values = Vec::with_capacity(values.len());
    for (idx, value) in values.iter().enumerate() {
        let item_path = format!("{path}[{idx}]");
        if let Some(repaired_value) = repair_json_schema(item_schema, value, &item_path, trace) {
            repaired_values.push(repaired_value);
            changed = true;
        } else {
            repaired_values.push(value.clone());
        }
    }
    changed.then_some(CborValue::Array(repaired_values))
}

fn schema_demands_type(type_schema: Option<&serde_json::Value>, expected: &str) -> bool {
    matches!(type_schema, Some(serde_json::Value::String(kind)) if kind == expected)
}

enum JsonTextKind {
    Object,
    Array,
}

fn parse_json_text_as(text: &str, kind: JsonTextKind) -> Option<CborValue> {
    let parsed = parse_json_text_rejecting_duplicate_keys(text).ok()?;
    match (&kind, &parsed) {
        (JsonTextKind::Object, serde_json::Value::Object(_))
        | (JsonTextKind::Array, serde_json::Value::Array(_)) => Some(crate::json_to_cbor(&parsed)),
        _ => None,
    }
}

fn parse_json_text_rejecting_duplicate_keys(
    text: &str,
) -> Result<serde_json::Value, serde_json::Error> {
    let mut deserializer = serde_json::Deserializer::from_str(text);
    let value = ValueNoDuplicateKeys.deserialize(&mut deserializer)?;
    deserializer.end()?;
    Ok(value)
}

struct ValueNoDuplicateKeys;

impl<'de> DeserializeSeed<'de> for ValueNoDuplicateKeys {
    type Value = serde_json::Value;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(ValueNoDuplicateKeysVisitor)
    }
}

struct ValueNoDuplicateKeysVisitor;

impl<'de> Visitor<'de> for ValueNoDuplicateKeysVisitor {
    type Value = serde_json::Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("any JSON value without duplicate object keys")
    }

    fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
        Ok(serde_json::Value::Bool(value))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
        Ok(serde_json::Value::Number(value.into()))
    }

    fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
        Ok(serde_json::Value::Number(value.into()))
    }

    fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        serde_json::Number::from_f64(value)
            .map(serde_json::Value::Number)
            .ok_or_else(|| E::custom("invalid JSON number"))
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Ok(serde_json::Value::String(value.to_owned()))
    }

    fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
        Ok(serde_json::Value::String(value))
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(serde_json::Value::Null)
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(serde_json::Value::Null)
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let mut values = Vec::new();
        while let Some(value) = seq.next_element_seed(ValueNoDuplicateKeys)? {
            values.push(value);
        }
        Ok(serde_json::Value::Array(values))
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut seen = path_std_collections::HashSet::new();
        let mut values = serde_json::Map::new();
        while let Some(key) = map.next_key::<String>()? {
            if !seen.insert(key.clone()) {
                return Err(de::Error::custom(format!("duplicate key `{key}`")));
            }
            let value = map.next_value_seed(ValueNoDuplicateKeys)?;
            values.insert(key, value);
        }
        Ok(serde_json::Value::Object(values))
    }
}

fn parse_integer_text(text: &str) -> Option<i64> {
    if text.is_empty() {
        return None;
    }
    let digits = text.strip_prefix('-').unwrap_or(text);
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

fn parse_boolean_text(text: &str) -> Option<bool> {
    match text {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

fn is_scalar_cbor(value: &CborValue) -> bool {
    matches!(
        value,
        CborValue::Null
            | CborValue::Bool(_)
            | CborValue::Integer(_)
            | CborValue::Float(_)
            | CborValue::Text(_)
            | CborValue::Bytes(_)
    )
}

fn cbor_text_key(key: &CborValue) -> Option<&str> {
    match key {
        CborValue::Text(key) => Some(key.as_str()),
        _ => None,
    }
}

fn validate_json_schema(
    schema: &serde_json::Value,
    value: &CborValue,
    path: &str,
) -> Result<(), ToolArgumentValidationError> {
    validate_json_schema_with_work(schema, value, path, &mut ValidationWork::new(false))
}

/// Diagnostic policy and test-only counters for one validation.
struct ValidationWork {
    /// Omit argument values and undeclared keys from diagnoses.
    hide_input: bool,
    /// Argument map entries visited while building borrowed key views.
    #[cfg(test)]
    indexed_entries: usize,
    /// Required property names tested against borrowed key views.
    #[cfg(test)]
    required_lookups: usize,
    /// Argument string keys visited by closed-object checks.
    #[cfg(test)]
    closed_key_visits: usize,
}

impl ValidationWork {
    /// Sets the diagnostic policy and starts with no recorded work.
    fn new(hide_input: bool) -> Self {
        Self {
            hide_input,
            #[cfg(test)]
            indexed_entries: 0,
            #[cfg(test)]
            required_lookups: 0,
            #[cfg(test)]
            closed_key_visits: 0,
        }
    }

    /// Records one argument map entry indexed by the production path.
    fn indexed_entry(&mut self) {
        #[cfg(test)]
        {
            self.indexed_entries += 1;
        }
    }

    /// Records one required-name membership lookup by the production path.
    fn required_lookup(&mut self) {
        #[cfg(test)]
        {
            self.required_lookups += 1;
        }
    }

    /// Records one ordered argument key visited by a closed-object check.
    fn closed_key_visit(&mut self) {
        #[cfg(test)]
        {
            self.closed_key_visits += 1;
        }
    }
}

/// Borrowed exact-name index plus the original argument order for one object.
struct ObjectKeyView<'a> {
    /// Original entries retained for ordered closed-object diagnostics.
    entries: &'a [(CborValue, CborValue)],
    /// Distinct string keys used for required-name membership checks.
    string_keys: path_std_collections::HashSet<&'a str>,
}

impl<'a> ObjectKeyView<'a> {
    /// Builds one borrowed key index with work linear in the argument map
    /// width.
    fn new(entries: &'a [(CborValue, CborValue)], work: &mut ValidationWork) -> Self {
        let mut string_keys = path_std_collections::HashSet::with_capacity(entries.len());
        for (key, _) in entries {
            work.indexed_entry();
            if let CborValue::Text(key) = key {
                string_keys.insert(key.as_str());
            }
        }
        Self {
            entries,
            string_keys,
        }
    }

    /// Tests exact membership without changing duplicate-key semantics.
    fn contains(&self, key: &str) -> bool {
        self.string_keys.contains(key)
    }

    /// Visits string keys in authored argument order, including duplicates.
    fn string_keys_in_input_order(&self) -> impl Iterator<Item = &'a str> + '_ {
        self.entries.iter().filter_map(|(key, _)| match key {
            CborValue::Text(key) => Some(key.as_str()),
            _ => None,
        })
    }
}

fn validate_json_schema_with_work(
    schema: &serde_json::Value,
    value: &CborValue,
    path: &str,
    work: &mut ValidationWork,
) -> Result<(), ToolArgumentValidationError> {
    match schema {
        serde_json::Value::Bool(true) => {
            return validate_finite_values(value, &|| path.to_owned(), work.hide_input);
        }
        serde_json::Value::Bool(false) => {
            return Err(ToolArgumentValidationError::new(
                path,
                "value is rejected by schema",
            ));
        }
        _ => {}
    }

    let Some(schema) = schema.as_object() else {
        return Ok(());
    };

    if let Some(type_schema) = schema.get("type")
        && !schema_type_matches(type_schema, value)
    {
        return Err(type_error(path, type_schema, value));
    }

    if let Some(enum_values) = schema.get("enum").and_then(serde_json::Value::as_array)
        && !enum_values
            .iter()
            .any(|allowed| json_enum_value_matches(allowed, value))
    {
        return Err(enum_error(
            path,
            enum_values,
            (!work.hide_input).then_some(value),
        ));
    }

    match value {
        CborValue::Map(entries) => validate_object_schema(schema, entries, path, work),
        CborValue::Array(values) => validate_array_schema(schema, values, path, work),
        CborValue::Text(text) => validate_string_schema(schema, text, path),
        CborValue::Integer(_) | CborValue::Float(_) => validate_number_schema(schema, value, path),
        _ => Ok(()),
    }
}

/// Compares one JSON enum member with a CBOR argument using JSON value
/// equality, including exact mixed integer/float comparison.
fn json_enum_value_matches(allowed: &serde_json::Value, value: &CborValue) -> bool {
    match (allowed, value) {
        (serde_json::Value::Null, CborValue::Null) => true,
        (serde_json::Value::Bool(allowed), CborValue::Bool(value)) => allowed == value,
        (serde_json::Value::String(allowed), CborValue::Text(value)) => allowed == value,
        (serde_json::Value::Number(allowed), value) => {
            compare_cbor_json_numbers(value, allowed) == Some(Ordering::Equal)
        }
        (serde_json::Value::Array(allowed), CborValue::Array(values)) => {
            allowed.len() == values.len()
                && allowed
                    .iter()
                    .zip(values)
                    .all(|(allowed, value)| json_enum_value_matches(allowed, value))
        }
        (serde_json::Value::Object(allowed), CborValue::Map(entries)) => {
            json_enum_object_matches(allowed, entries)
        }
        _ => false,
    }
}

/// Orders a CBOR number against a JSON number without rounding either integer.
fn compare_cbor_json_numbers(value: &CborValue, bound: &serde_json::Number) -> Option<Ordering> {
    let integer_bound = bound
        .as_i64()
        .map(i128::from)
        .or_else(|| bound.as_u64().map(i128::from));
    match (value, integer_bound) {
        (CborValue::Integer(value), Some(bound)) => Some(i128::from(*value).cmp(&bound)),
        (CborValue::Integer(value), None) => {
            compare_float_integer(bound.as_f64()?, i128::from(*value)).map(Ordering::reverse)
        }
        (CborValue::Float(value), Some(bound)) => compare_float_integer(*value, bound),
        (CborValue::Float(value), None) if value.is_finite() => value.partial_cmp(&bound.as_f64()?),
        _ => None,
    }
}

/// Orders a finite float against an integer in the CBOR integer range.
fn compare_float_integer(float: f64, integer: i128) -> Option<Ordering> {
    // CBOR represents integers in [-2^64, 2^64 - 1].
    const CBOR_INTEGER_LIMIT: f64 = 18_446_744_073_709_551_616.0;

    if !float.is_finite() {
        return None;
    }
    if float < -CBOR_INTEGER_LIMIT {
        return Some(Ordering::Less);
    }
    if CBOR_INTEGER_LIMIT <= float {
        return Some(Ordering::Greater);
    }
    // The cast truncates toward zero. If it lands on the integer, the
    // fractional part decides which side of the integer the float is on.
    match (float as i128).cmp(&integer) {
        Ordering::Equal => float.fract().partial_cmp(&0.0),
        order => Some(order),
    }
}

/// Matches a JSON object against a CBOR map without admitting duplicate or
/// non-string keys.
fn json_enum_object_matches(
    allowed: &serde_json::Map<String, serde_json::Value>,
    entries: &[(CborValue, CborValue)],
) -> bool {
    if allowed.len() != entries.len() {
        return false;
    }

    let mut seen = path_std_collections::HashSet::with_capacity(entries.len());
    entries.iter().all(|(key, value)| {
        let CborValue::Text(key) = key else {
            return false;
        };
        seen.insert(key.as_str())
            && allowed
                .get(key)
                .is_some_and(|allowed| json_enum_value_matches(allowed, value))
    })
}

fn schema_type_matches(type_schema: &serde_json::Value, value: &CborValue) -> bool {
    match type_schema {
        serde_json::Value::String(kind) => schema_type_name_matches(kind, value),
        serde_json::Value::Array(kinds) => kinds.iter().any(|kind| {
            kind.as_str()
                .is_some_and(|kind| schema_type_name_matches(kind, value))
        }),
        _ => true,
    }
}

fn schema_type_name_matches(kind: &str, value: &CborValue) -> bool {
    match kind {
        "object" => matches!(value, CborValue::Map(_)),
        "array" => matches!(value, CborValue::Array(_)),
        "string" => matches!(value, CborValue::Text(_)),
        "boolean" => matches!(value, CborValue::Bool(_)),
        "integer" => matches!(value, CborValue::Integer(_)),
        "number" => matches!(value, CborValue::Integer(_) | CborValue::Float(_)),
        "null" => matches!(value, CborValue::Null),
        _ => true,
    }
}

fn type_error(
    path: &str,
    type_schema: &serde_json::Value,
    value: &CborValue,
) -> ToolArgumentValidationError {
    let expected = match type_schema {
        serde_json::Value::String(kind) => kind.clone(),
        serde_json::Value::Array(kinds) => kinds
            .iter()
            .filter_map(serde_json::Value::as_str)
            .take(MAX_DIAGNOSTIC_ITEMS)
            .collect::<Vec<_>>()
            .join(" or "),
        _ => "expected schema type".to_owned(),
    };
    if path == "$" && expected == "object" {
        ToolArgumentValidationError::new(
            path,
            format!(
                "arguments must be an object; expected object, got {}",
                cbor_type_name(value)
            ),
        )
    } else {
        ToolArgumentValidationError::new(
            path,
            format!("expected {expected}, got {}", cbor_type_name(value)),
        )
    }
}

fn enum_error(
    path: &str,
    enum_values: &[serde_json::Value],
    value: Option<&CborValue>,
) -> ToolArgumentValidationError {
    let allowed = enum_values
        .iter()
        .take(MAX_DIAGNOSTIC_ITEMS)
        .map(short_json_value)
        .collect::<Vec<_>>();
    let allowed = bounded_list(allowed, enum_values.len());
    let mut message = match value {
        Some(value) => {
            let rendered = short_cbor_value(value);
            let rendered = if matches!(value, CborValue::Float(_)) {
                bounded_text(&rendered, MAX_DIAGNOSTIC_ITEM_CHARS)
            } else {
                rendered
            };
            format!("invalid enum value {rendered}; allowed values: {allowed}")
        }
        None => format!("invalid enum value; allowed values: {allowed}"),
    };
    if let Some(CborValue::Text(text)) = value
        && let Some(suggestion) = nearest_name_suggestion(
            text,
            enum_values.iter().filter_map(serde_json::Value::as_str),
        )
    {
        message.push_str(&format!("; did you mean `{suggestion}`?"));
    }
    ToolArgumentValidationError::new(path, message)
}

fn validate_object_schema(
    schema: &serde_json::Map<String, serde_json::Value>,
    entries: &[(CborValue, CborValue)],
    path: &str,
    work: &mut ValidationWork,
) -> Result<(), ToolArgumentValidationError> {
    let properties = schema
        .get("properties")
        .and_then(serde_json::Value::as_object);
    let required = schema.get("required").and_then(serde_json::Value::as_array);
    let closed = matches!(
        schema.get("additionalProperties"),
        Some(serde_json::Value::Bool(false))
    );
    let key_view = (required.is_some() || closed).then(|| ObjectKeyView::new(entries, work));

    if let Some(required) = required {
        let key_view = key_view
            .as_ref()
            .expect("required object schema builds an argument key view");
        let missing = required
            .iter()
            .filter_map(serde_json::Value::as_str)
            .filter(|required_name| {
                work.required_lookup();
                !key_view.contains(required_name)
            })
            .take(MAX_DIAGNOSTIC_ITEMS + 1)
            .collect::<Vec<_>>();
        if !missing.is_empty() {
            return Err(missing_required_error(path, &missing));
        }
    }

    if closed {
        let unknown = key_view
            .as_ref()
            .expect("closed object schema builds an argument key view")
            .string_keys_in_input_order()
            .filter(|field_name| {
                work.closed_key_visit();
                properties.is_none_or(|properties| !properties.contains_key(*field_name))
            })
            .take(MAX_DIAGNOSTIC_ITEMS + 1)
            .collect::<Vec<_>>();
        if !unknown.is_empty() {
            let mut allowed = properties
                .into_iter()
                .flat_map(serde_json::Map::keys)
                .map(String::as_str)
                .take(MAX_DIAGNOSTIC_ITEMS + 1)
                .collect::<Vec<_>>();
            allowed.sort_unstable();
            return Err(unexpected_properties_error(
                path,
                (!work.hide_input).then_some(unknown.as_slice()),
                &allowed,
            ));
        }
    }

    for (key, field_value) in entries {
        let CborValue::Text(field_name) = key else {
            return Err(ToolArgumentValidationError::new(
                path,
                "object keys must be strings",
            ));
        };
        if let Some(field_schema) = properties.and_then(|properties| properties.get(field_name)) {
            validate_json_schema_with_work(
                field_schema,
                field_value,
                &child_path(path, field_name),
                work,
            )?;
            continue;
        }
        match schema.get("additionalProperties") {
            Some(serde_json::Value::Bool(false)) => {}
            Some(additional_schema @ serde_json::Value::Object(_)) => {
                let segment = if work.hide_input { "*" } else { field_name };
                validate_json_schema_with_work(
                    additional_schema,
                    field_value,
                    &child_path(path, segment),
                    work,
                )?;
            }
            Some(serde_json::Value::Bool(true)) | None => {
                let segment = if work.hide_input { "*" } else { field_name };
                validate_finite_values(
                    field_value,
                    &|| child_path(path, segment),
                    work.hide_input,
                )?;
            }
            Some(_) => {}
        }
    }

    Ok(())
}

fn child_path(parent: &str, field: &str) -> String {
    let field = bounded_text(field, MAX_DIAGNOSTIC_ITEM_CHARS);
    if parent == "$" {
        format!("$.{field}")
    } else {
        format!("{parent}.{field}")
    }
}

fn item_path(parent: &str, index: usize) -> String {
    format!("{parent}[{index}]")
}

fn missing_required_error(path: &str, names: &[&str]) -> ToolArgumentValidationError {
    let total = names.len();
    let quoted = bounded_list(
        names
            .iter()
            .take(MAX_DIAGNOSTIC_ITEMS)
            .map(|name| format!("`{}`", bounded_text(name, MAX_DIAGNOSTIC_ITEM_CHARS)))
            .collect::<Vec<_>>(),
        total,
    );
    let noun = if path == "$" { "argument" } else { "property" };
    ToolArgumentValidationError::new(path, format!("missing required {noun}(s): {quoted}"))
}

fn unexpected_properties_error(
    path: &str,
    names: Option<&[&str]>,
    allowed: &[&str],
) -> ToolArgumentValidationError {
    let allowed = if allowed.is_empty() {
        "none".to_owned()
    } else {
        bounded_list(
            allowed
                .iter()
                .take(MAX_DIAGNOSTIC_ITEMS)
                .map(|name| format!("`{}`", bounded_text(name, MAX_DIAGNOSTIC_ITEM_CHARS)))
                .collect::<Vec<_>>(),
            allowed.len(),
        )
    };
    let noun = if path == "$" { "argument" } else { "property" };
    let unexpected = match names {
        Some(names) => {
            let quoted = bounded_list(
                names
                    .iter()
                    .take(MAX_DIAGNOSTIC_ITEMS)
                    .map(|name| format!("`{}`", bounded_text(name, MAX_DIAGNOSTIC_ITEM_CHARS)))
                    .collect(),
                names.len(),
            );
            format!("unexpected {noun}(s): {quoted}")
        }
        None => format!("unexpected {noun}(s)"),
    };
    ToolArgumentValidationError::new(path, format!("{unexpected}; allowed fields: {allowed}"))
}

fn bounded_list(items: Vec<String>, total_items: usize) -> String {
    let shown = items.len().min(MAX_DIAGNOSTIC_ITEMS);
    let mut rendered = items.into_iter().take(shown).collect::<Vec<_>>();
    if shown < total_items {
        rendered.push("… and more".to_owned());
    }
    rendered.join(", ")
}

fn validate_array_schema(
    schema: &serde_json::Map<String, serde_json::Value>,
    values: &[CborValue],
    path: &str,
    work: &mut ValidationWork,
) -> Result<(), ToolArgumentValidationError> {
    if let Some(min_items) =
        violated_count_bound(schema.get("minItems"), values.len(), Ordering::Less)
    {
        return Err(ToolArgumentValidationError::new(
            path,
            format!("must contain at least {min_items} item(s)"),
        ));
    }
    if let Some(max_items) =
        violated_count_bound(schema.get("maxItems"), values.len(), Ordering::Greater)
    {
        return Err(ToolArgumentValidationError::new(
            path,
            format!("must contain at most {max_items} item(s)"),
        ));
    }
    let item_schema = schema.get("items");
    for (idx, item) in values.iter().enumerate() {
        if let Some(item_schema) = item_schema {
            validate_json_schema_with_work(item_schema, item, &item_path(path, idx), work)?;
        } else {
            validate_finite_values(item, &|| item_path(path, idx), work.hide_input)?;
        }
    }
    Ok(())
}

fn validate_string_schema(
    schema: &serde_json::Map<String, serde_json::Value>,
    text: &str,
    path: &str,
) -> Result<(), ToolArgumentValidationError> {
    let len = text.chars().count();
    if let Some(min_len) = violated_count_bound(schema.get("minLength"), len, Ordering::Less) {
        return Err(ToolArgumentValidationError::new(
            path,
            format!("must contain at least {min_len} character(s)"),
        ));
    }
    if let Some(max_len) = violated_count_bound(schema.get("maxLength"), len, Ordering::Greater) {
        return Err(ToolArgumentValidationError::new(
            path,
            format!("must contain at most {max_len} character(s)"),
        ));
    }
    Ok(())
}

/// Returns a violated nonnegative integral schema count without rounding the
/// actual count or narrowing the bound to a machine word.
fn violated_count_bound(
    bound: Option<&serde_json::Value>,
    count: usize,
    violation: Ordering,
) -> Option<&serde_json::Number> {
    let bound = bound?.as_number()?;
    let count = count as u64;
    let order = if let Some(bound) = bound.as_u64() {
        count.cmp(&bound)
    } else {
        let bound = bound.as_f64()?;
        if bound < 0.0 || bound.fract() != 0.0 {
            return None;
        }
        compare_float_integer(bound, i128::from(count))?.reverse()
    };
    (order == violation).then_some(bound)
}

/// Checks the numeric domain of values a permissive schema otherwise skips.
/// Builds paths only on error; no nested fields in this subtree are declared.
fn validate_finite_values(
    value: &CborValue,
    path: &dyn Fn() -> String,
    hide_input: bool,
) -> Result<(), ToolArgumentValidationError> {
    match value {
        CborValue::Float(value) if !value.is_finite() => {
            return Err(non_finite_number_error(&path()));
        }
        CborValue::Array(values) => {
            for (idx, item) in values.iter().enumerate() {
                validate_finite_values(item, &|| item_path(&path(), idx), hide_input)?;
            }
        }
        CborValue::Map(entries) => {
            for (key, value) in entries {
                let segment = if hide_input {
                    "*"
                } else {
                    cbor_text_key(key).unwrap_or("*")
                };
                validate_finite_values(value, &|| child_path(&path(), segment), hide_input)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn non_finite_number_error(path: &str) -> ToolArgumentValidationError {
    ToolArgumentValidationError::new(path, "number must be finite")
}

fn validate_number_schema(
    schema: &serde_json::Map<String, serde_json::Value>,
    value: &CborValue,
    path: &str,
) -> Result<(), ToolArgumentValidationError> {
    if let CborValue::Float(value) = value
        && !value.is_finite()
    {
        return Err(non_finite_number_error(path));
    }
    if let Some(minimum) = schema.get("minimum").and_then(serde_json::Value::as_number)
        && compare_cbor_json_numbers(value, minimum) == Some(Ordering::Less)
    {
        return Err(ToolArgumentValidationError::new(
            path,
            format!("must be at least {minimum}"),
        ));
    }
    if let Some(maximum) = schema.get("maximum").and_then(serde_json::Value::as_number)
        && compare_cbor_json_numbers(value, maximum) == Some(Ordering::Greater)
    {
        return Err(ToolArgumentValidationError::new(
            path,
            format!("must be at most {maximum}"),
        ));
    }
    Ok(())
}

fn cbor_type_name(value: &CborValue) -> &'static str {
    match value {
        CborValue::Null => "null",
        CborValue::Bool(_) => "boolean",
        CborValue::Integer(_) => "integer",
        CborValue::Float(_) => "number",
        CborValue::Bytes(_) => "bytes",
        CborValue::Text(_) => "string",
        CborValue::Array(_) => "array",
        CborValue::Map(_) => "object",
        CborValue::Tag(_, _) => "tagged value",
        _ => "value",
    }
}

fn short_json_value(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(text) => {
            format!("`{}`", bounded_text(text, MAX_DIAGNOSTIC_ITEM_CHARS))
        }
        _ => bounded_text(&value.to_string(), MAX_DIAGNOSTIC_ITEM_CHARS),
    }
}

fn short_cbor_value(value: &CborValue) -> String {
    match value {
        CborValue::Text(text) => {
            format!("`{}`", bounded_text(text, MAX_DIAGNOSTIC_ITEM_CHARS))
        }
        CborValue::Integer(value) => {
            let value: i128 = (*value).into();
            value.to_string()
        }
        CborValue::Float(value) => value.to_string(),
        CborValue::Bool(value) => value.to_string(),
        CborValue::Null => "null".to_owned(),
        _ => cbor_type_name(value).to_owned(),
    }
}

fn bounded_text(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let mut out = chars.by_ref().take(max_chars).collect::<String>();
    if chars.next().is_some() {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests;
