//! Test-only thin executable for exercising the real Tau CLI command path.

fn main() -> std::process::ExitCode {
    #[cfg(feature = "codemode-integration-tests")]
    tau_e2e_tests::register_codemode_workers();
    // SAFETY: still single-threaded; only registered a function pointer.
    #[allow(unsafe_code)]
    unsafe {
        tau_cli::main_with_args()
    }
}
