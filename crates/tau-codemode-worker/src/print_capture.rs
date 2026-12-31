use crate::shared::{MAX_OUTPUT, remaining_memory};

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
    pub(super) fn finish(
        self,
        outcome: &mut String,
        save: impl FnOnce(&str, String) -> bool,
    ) -> String {
        if self.total <= MAX_OUTPUT - outcome.len() {
            return self.prefix;
        }

        let visible =
            self.prefix[..self.prefix.floor_char_boundary(MAX_OUTPUT - outcome.len())].to_owned();
        let total = self.total;
        let recovery = self.save(save);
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
        let visible_budget = (outcome_budget - outcome.len()).saturating_sub(1);
        let visible = &visible[..visible.floor_char_boundary(visible_budget)];
        if !visible.is_empty() {
            printed.push_str(visible);
            printed.push('\n');
        }
        printed
    }

    /// Save the retained prefix and describe the actual recovery available.
    fn save(self, save: impl FnOnce(&str, String) -> bool) -> String {
        let Self { prefix, total } = self;
        let retained = prefix.len();
        // Leave room for a VM copy and feed bookkeeping.
        if remaining_memory() < retained + 64 * 1024 {
            "not saved; low VM memory".to_owned()
        } else if save(GLOBAL, prefix) {
            let extent = if retained == total {
                "complete output".to_owned()
            } else {
                format!("first {retained} bytes only")
            };
            format!("{extent} in {GLOBAL} in this VM; next successful overflow save replaces it")
        } else {
            format!("could not confirm saving this output in {GLOBAL}")
        }
    }
}
