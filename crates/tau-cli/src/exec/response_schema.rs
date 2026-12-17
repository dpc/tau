//! The script's contract applies to the settled answer, never to individual
//! provider attempts, tool arguments or compacted context. Keep validation
//! and retries aligned with explicit replies to `tau message --wait-response`.

use std::path::Path;

use tau_harness::response_schema::{MAX_CORRECTIONS, ResponseValidator};

use super::{CliError, ExecError};

/// Prepared once before launching the daemon; shared by all response attempts.
pub(crate) struct ResponseSchema {
    /// A transient copy for compatible providers on tool-free turns.
    pub(crate) hint: Box<serde_json::Value>,
    /// Compact schema in the ordinary literal user prompt.
    instruction: String,
    /// CLI-local validator without HTTP or filesystem retrieval.
    validator: ResponseValidator,
}

impl ResponseSchema {
    /// Read and compile the input under the exec startup deadline.
    pub(crate) fn load(path: &Path) -> Result<Self, CliError> {
        let source = std::fs::read_to_string(path)
            .map_err(|error| invalid(format!("cannot read {}: {error}", path.display())))?;
        let (schema, validator) = ResponseValidator::compile(&source).map_err(invalid)?;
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
        let Err(reason) = self.validator.validate(answer) else {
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
