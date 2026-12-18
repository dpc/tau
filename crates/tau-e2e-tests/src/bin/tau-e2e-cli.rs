//! Test-only thin executable for exercising the real Tau CLI command path.

fn main() -> std::process::ExitCode {
    // SAFETY: first operation in this single-threaded process.
    #[allow(unsafe_code)]
    unsafe {
        tau_cli::main_with_args()
    }
}
