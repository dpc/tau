use std::io::{Error, ErrorKind};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    if args.any(|arg| arg == "--workdir") {
        let dir = args
            .next()
            .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "--workdir requires a directory"))?;
        std::env::set_current_dir(dir)?;
        // Check the actual cwd, not the argument, which may name a symlink.
        if std::env::current_dir()?.to_str().is_none() {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "--workdir resolves to a directory whose path is not valid UTF-8",
            )
            .into());
        }
    }
    tau_ext_shell::run_stdio()
}
