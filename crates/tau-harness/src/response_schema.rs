//! Keep `tau exec` and `tau message --wait-response` in sync on schema
//! validation and correction limits. Exec validates a settled answer in the
//! CLI; only the receiving harness can reject a message tool reply in place.

#[cfg(test)]
mod tests;
mod unique_json;

/// Number of further submissions allowed after the first invalid answer.
pub const MAX_CORRECTIONS: u8 = 2;

/// Compiled JSON Schema without HTTP or filesystem retrieval.
pub struct ResponseValidator(jsonschema::Validator);

impl ResponseValidator {
    /// Parse and compile a schema, returning its value for prompt instructions.
    pub fn compile(source: &str) -> Result<(serde_json::Value, Self), String> {
        let schema = unique_json::parse(source)?;
        let validator = jsonschema::options()
            .should_validate_formats(false)
            .build(&schema)
            .map_err(|error| format!("cannot compile: {}", failure(&error)))?;
        Ok((schema, Self(validator)))
    }

    /// Validate exactly one JSON value without echoing rejected content.
    pub fn validate(&self, answer: &str) -> Result<(), String> {
        let value = unique_json::parse(answer)?;
        self.0
            .validate(&value)
            .map_err(|error| answer_failure(&value, &error))
    }
}

// The instance and even its property names can contain arbitrary model text.
// Quote only the caller's schema location, never the rejected instance.
fn failure(error: &jsonschema::ValidationError<'_>) -> String {
    let path = error.schema_path().as_str();
    let path = &path[..path.floor_char_boundary(160)];
    format!("{} failed at schema path {path:?}", error.kind().keyword())
}

// Show array positions without copying arbitrary instance keys into a user
// prompt.
fn answer_failure(value: &serde_json::Value, error: &jsonschema::ValidationError<'_>) -> String {
    use std::fmt::Write;
    let mut reason = failure(error);
    let mut current = value;
    for segment in error.instance_path().segments() {
        let key = segment.to_string();
        let next = match current {
            serde_json::Value::Array(items) => {
                let Ok(index) = key.parse::<usize>() else {
                    break;
                };
                let _ = write!(reason, " [{index}]");
                items.get(index)
            }
            _ => current.get(&key),
        };
        let Some(next) = next else { break };
        current = next;
        if reason.len() >= 240 {
            break;
        }
    }
    reason
}
