//! Keep `tau exec` and `tau message --wait-response` aligned for scripts.
//! Admission differs (new prompt vs. durable delivery); corrections share
//! the same budget and wording. Only the final result belongs on stdout.

use std::io::{self, Write as _};
use std::sync::mpsc;
use std::thread;

use tau_harness::response_schema::MAX_CORRECTIONS;

use crate::CliError;

/// Content-free observations, never answer text or validator details.
#[derive(Debug, Eq, PartialEq)]
pub(crate) enum Progress {
    /// The private harness admitted the initial prompt.
    PromptAccepted,
    /// The receiving harness committed the message.
    MessageDelivered,
    /// A correction was requested after validation failed.
    CorrectionRequested(u8),
}

impl Progress {
    /// Print one progress line independently of the result format.
    pub(crate) fn report(self) -> Result<(), CliError> {
        let mut stderr = io::stderr().lock();
        match self {
            Self::PromptAccepted => writeln!(stderr, "prompt accepted"),
            Self::MessageDelivered => writeln!(stderr, "message delivered"),
            Self::CorrectionRequested(n) => writeln!(
                stderr,
                "invalid response; correction requested ({n}/{MAX_CORRECTIONS})"
            ),
        }?;
        Ok(())
    }
}

/// Completion after the last queued notice has been written or stderr failed.
type WriteResult = mpsc::Receiver<Result<(), CliError>>;

/// Write progress independently of the protocol deadline. Only admission and
/// up to MAX_CORRECTIONS notices are queued. Drop the sender to finish.
pub(crate) fn progress_writer(
    mut report: impl FnMut(Progress) -> Result<(), CliError> + Send + 'static,
) -> io::Result<(mpsc::Sender<Progress>, WriteResult)> {
    let (tx, rx) = mpsc::channel();
    let (done, result) = mpsc::channel();
    thread::Builder::new()
        .name("tau-cli-progress".to_owned())
        .spawn(move || {
            let _ = done.send(rx.into_iter().try_for_each(&mut report));
        })?;
    Ok((tx, result))
}
