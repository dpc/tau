#[cfg(feature = "codemode")]
#[global_allocator]
static ALLOCATOR: tau_codemode_worker::WorkerAllocator = tau_codemode_worker::WorkerAllocator;

fn main() -> std::process::ExitCode {
    // Dispatch before config, logging or threads. Only a dedicated child
    // keeps Monty's live-byte counter and worker OOM exit behavior.
    if let Some(result) = worker_invocation() {
        return match result {
            Ok(()) => std::process::ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("{error}");
                std::process::ExitCode::FAILURE
            }
        };
    }
    #[cfg(feature = "codemode")]
    {
        tau_codemode_worker::WorkerAllocator::bypass_counting();
        tau_harness::register_codemode_workers(std::env::current_exe);
    }

    // SAFETY: still single-threaded; no CLI initialization yet.
    #[allow(unsafe_code)]
    unsafe {
        tau_cli::main_with_args_and_components(&[
            tau_cli::Component {
                name: "ext-shell",
                runner: tau_ext_shell::run_stdio,
                logging: tau_cli::ComponentLogging::RunnerManaged,
            },
            tau_cli::Component {
                name: "ext-test-dummy",
                runner: tau_ext_test_dummy::run_stdio,
                logging: tau_cli::ComponentLogging::RunnerManaged,
            },
            tau_cli::Component {
                name: "ext-provider-builtin",
                runner: tau_ext_provider_builtin::run_stdio,
                logging: tau_cli::ComponentLogging::RunnerManaged,
            },
            tau_cli::Component {
                name: "ext-std-notifications",
                runner: tau_ext_std_notifications::run_stdio,
                logging: tau_cli::ComponentLogging::RunnerManaged,
            },
            tau_cli::Component {
                name: "ext-utils",
                runner: tau_ext_utils::run_stdio,
                logging: tau_cli::ComponentLogging::RunnerManaged,
            },
            tau_cli::Component {
                name: "ext-image-command",
                runner: tau_ext_provider_builtin::run_image_command_stdio,
                logging: tau_cli::ComponentLogging::RunnerManaged,
            },
            tau_cli::Component {
                name: "ext-websearch",
                runner: tau_ext_websearch::run_stdio,
                logging: tau_cli::ComponentLogging::RunnerManaged,
            },
        ])
    }
}

fn worker_invocation() -> Option<std::io::Result<()>> {
    use tau_harness::{PYTHON_WORKER_ARG, SCHEME_WORKER_ARG};

    let mut args = std::env::args_os().skip(1);
    let selector = args.next()?;
    if args.next().is_some() {
        return None;
    }
    match selector.to_str()? {
        #[cfg(feature = "codemode")]
        PYTHON_WORKER_ARG => Some(tau_codemode_worker::run_python()),
        #[cfg(feature = "codemode")]
        SCHEME_WORKER_ARG => Some(tau_codemode_worker::run_scheme()),
        #[cfg(not(feature = "codemode"))]
        PYTHON_WORKER_ARG | SCHEME_WORKER_ARG => Some(Err(std::io::Error::other(
            "Tau was built without the codemode feature",
        ))),
        _ => None,
    }
}
