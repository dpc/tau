use std::borrow::Cow;

use monty::MontyRepl;
use monty_types::{MontyException, MontyObject, PrintWriter, PrintWriterCallback};

use super::MAX_OUTPUT;

const MAX_RETAINED: usize = 1024 * 1024;
const GLOBAL: &str = "_tau_last_print";
const OUTCOME_OMISSION: &str = "\n[exec outcome truncated]";

/// One snippet's interleaved stdout and stderr, including host-call resumes.
#[derive(Default)]
pub(super) struct PrintCapture {
    /// Longest contiguous UTF-8 prefix within the recovery budget.
    prefix: String,
    /// Total bytes emitted, including discarded fragments.
    total: usize,
}

impl PrintCapture {
    pub(super) fn append(&mut self, text: &str) {
        // Once a character doesn't fit, even a shorter one would leave a gap.
        if self.total == self.prefix.len() && self.total < MAX_RETAINED {
            let end = text.floor_char_boundary(MAX_RETAINED - self.total);
            self.prefix.push_str(&text[..end]);
        }
        self.total = self.total.saturating_add(text.len());
    }

    /// Budget print and outcome together, and publish print overflow before
    /// the next snippet, even if that snippet fails to parse.
    pub(super) fn finish(self, repl: &mut MontyRepl, outcome: &mut String) -> String {
        if self.total <= MAX_OUTPUT - outcome.len() {
            return self.prefix;
        }

        let preview =
            self.prefix[..self.prefix.floor_char_boundary(MAX_OUTPUT - outcome.len())].to_owned();
        let total = self.total;
        let recovery = self.save(repl);
        let mut printed = format!("Print truncated ({total} bytes): {recovery}.\n");

        // The notice has priority so the model always knows whether it can
        // recover the prints. Spend the remaining budget on the outcome first.
        let outcome_budget = MAX_OUTPUT - printed.len();
        if outcome_budget < outcome.len() {
            outcome.truncate(outcome.floor_char_boundary(outcome_budget - OUTCOME_OMISSION.len()));
            outcome.push_str(OUTCOME_OMISSION);
            // Don't reuse spare bytes from rounding the outcome down: they
            // could fit the entire print and make the recovery notice false.
            return printed;
        }
        let preview_budget = (outcome_budget - outcome.len()).saturating_sub(1);
        let preview = &preview[..preview.floor_char_boundary(preview_budget)];
        if !preview.is_empty() {
            printed.push_str(preview);
            printed.push('\n');
        }
        printed
    }

    /// Save the retained prefix and describe the actual recovery available.
    fn save(self, repl: &mut MontyRepl) -> String {
        let Self { prefix, total } = self;
        let retained = prefix.len();
        // Monty can bind inputs before checking its memory limit. Leave room
        // for a VM copy and feed bookkeeping before attempting publication.
        if crate::remaining_memory() < retained + 64 * 1024 {
            "not saved; low VM memory".to_owned()
        } else {
            // Inject data as a named input, never source. Monty skips empty
            // feeds.
            let inputs = vec![(GLOBAL.to_owned(), MontyObject::string(prefix))];
            if repl.feed_run("pass", inputs, PrintWriter::Disabled).is_ok() {
                let extent = if retained == total {
                    "complete output".to_owned()
                } else {
                    format!("first {retained} bytes only")
                };
                format!(
                    "{extent} in {GLOBAL} in this VM; next successful overflow save replaces it"
                )
            } else {
                format!("could not confirm saving this output in {GLOBAL}")
            }
        }
    }
}

impl PrintWriterCallback for PrintCapture {
    fn stdout_write(&mut self, output: Cow<'_, str>) -> Result<(), MontyException> {
        self.append(&output);
        Ok(())
    }

    fn stdout_push(&mut self, end: char) -> Result<(), MontyException> {
        self.append(end.encode_utf8(&mut [0; 4]));
        Ok(())
    }
}
