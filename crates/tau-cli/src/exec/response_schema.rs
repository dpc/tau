//! The script's contract applies to the settled answer, never to individual
//! provider attempts, tool arguments or compacted context.

mod unique_json;

use std::path::Path;

use super::{CliError, ExecError};

const MAX_CORRECTIONS: u8 = 2;

/// Prepared once before launching the daemon; shared by all response attempts.
pub(crate) struct ResponseSchema {
    /// A transient copy for compatible providers on tool-free turns.
    pub(crate) hint: Box<serde_json::Value>,
    /// Compact schema in the ordinary literal user prompt.
    instruction: String,
    /// CLI-local validator without HTTP or filesystem retrieval.
    validator: jsonschema::Validator,
}

impl ResponseSchema {
    /// Read and compile the input under the exec startup deadline.
    pub(crate) fn load(path: &Path) -> Result<Self, CliError> {
        let source = std::fs::read_to_string(path)
            .map_err(|error| invalid(format!("cannot read {}: {error}", path.display())))?;
        let schema = unique_json::parse(&source).map_err(invalid)?;
        let validator = jsonschema::options()
            .should_validate_formats(false)
            .build(&schema)
            .map_err(|error| invalid(format!("cannot compile: {}", failure(&error))))?;
        Ok(Self {
            instruction: format!(
                "Return exactly one JSON value with unique object keys as your final answer, without Markdown or explanation. JSON Schema: {schema}"
            ),
            hint: Box::new(schema),
            validator,
        })
    }

    /// Append the output requirement without reinterpreting the literal task.
    pub(super) fn instruct(&self, prompt: &mut String) {
        prompt.push_str("\n\n");
        prompt.push_str(&self.instruction);
    }

    /// Request a new user turn only for a settled, invalid answer.
    pub(crate) fn correction(&self, answer: &str, sent: u8) -> Result<Option<String>, CliError> {
        let Err(reason) = unique_json::parse(answer).and_then(|value| {
            self.validator
                .validate(&value)
                .map_err(|error| answer_failure(&value, &error))
        }) else {
            return Ok(None);
        };
        if MAX_CORRECTIONS <= sent {
            return Err(CliError::Exec(ExecError::SchemaMismatch(format!(
                "answer failed response schema after {} attempts: {reason}",
                sent + 1
            ))));
        }
        let mut prompt = format!(
            "tau exec correction {}/{MAX_CORRECTIONS}: {reason}. Correct the answer using prior work. Do not repeat the task or actions.",
            sent + 1
        );
        self.instruct(&mut prompt);
        Ok(Some(prompt))
    }
}

fn invalid(reason: String) -> CliError {
    CliError::Exec(ExecError::Input(format!(
        "invalid response schema: {reason}"
    )))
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
