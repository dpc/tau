mod marker;
mod rollup;
mod source;
mod trial;

use std::io;
use std::path::Path;
use std::process::ExitCode;

use jiff::civil::Date;

const USAGE: &str = "\
invalid-tool-calls weekly SESSIONS FROM UNTIL
invalid-tool-calls score-trial TRIAL [--instrumentation-verified]

Weekly dates are YYYY-MM-DD in UTC (FROM inclusive, UNTIL exclusive).
Reports are aggregate JSON. Score-trial reads saved files; it never runs Tau or grades a task.";

fn run(args: &[String]) -> Result<(), String> {
    let report = match args {
        [cmd, root, from, until] if cmd == "weekly" => {
            let parse_date = |s: &str| {
                s.parse::<Date>()
                    .ok()
                    .filter(|date| date.to_string() == s)
                    .ok_or("expected YYYY-MM-DD")
            };
            let (from, until) = (parse_date(from)?, parse_date(until)?);
            if until <= from {
                return Err("FROM must be before UNTIL".into());
            }
            rollup::weekly(Path::new(root), from, until)?
        }
        [cmd, dir] if cmd == "score-trial" => trial::score(Path::new(dir), false)?,
        [cmd, dir, flag] if cmd == "score-trial" && flag == "--instrumentation-verified" => {
            trial::score(Path::new(dir), true)?
        }
        [cmd] if cmd == "--help" || cmd == "-h" => {
            println!("{USAGE}");
            return Ok(());
        }
        _ => return Err(format!("usage:\n{USAGE}")),
    };
    let stdout = io::stdout();
    let mut output = stdout.lock();
    serde_json::to_writer_pretty(&mut output, &report).map_err(|err| err.to_string())?;
    io::Write::write_all(&mut output, b"\n").map_err(|err| err.to_string())
}

fn main() -> ExitCode {
    match run(&std::env::args().skip(1).collect::<Vec<_>>()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("invalid-tool-calls: {err}");
            ExitCode::FAILURE
        }
    }
}
