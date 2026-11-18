use std::env;
use std::error::Error;
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::os::unix::ffi::OsStringExt as _;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

const LINK: &str = ".agents/skills/linked-specs-skills";
const EXCLUDE: &[u8] = b"/.agents/skills/linked-specs-skills";
const SKILLS_SUFFIX: &str = "share/agents/skills";

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("install-linked-specs-skills: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    let mut args = env::args_os().skip(1);
    let Some(skills) = args.next().filter(|_| args.next().is_none()) else {
        return Err("usage: install-linked-specs-skills <skills-directory>".into());
    };
    let skills = Path::new(&skills);
    if !is_managed_target(skills) || !skills.is_dir() {
        return Err(format!(
            "expected a Linked Specs skills directory in /nix/store: {}",
            skills.display()
        )
        .into());
    }

    let root = git_path(&["--show-toplevel"])?;
    let exclude = git_path(&["--path-format=absolute", "--git-path", "info/exclude"])?;
    install_link(&root.join(LINK), skills)?;
    add_exclude(&exclude)?;
    Ok(())
}

fn git_path(args: &[&str]) -> Result<PathBuf, Box<dyn Error>> {
    let output = Command::new(option_env!("TAU_LINKED_SPECS_GIT").unwrap_or("git"))
        .arg("rev-parse")
        .args(args)
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "git rev-parse {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim_end()
        )
        .into());
    }
    // Git appends one LF to the path, whose bytes need not be UTF-8.
    let mut path = output.stdout;
    if path.pop() != Some(b'\n') || path.is_empty() {
        return Err("git rev-parse did not return a path".into());
    }
    Ok(OsString::from_vec(path).into())
}

fn is_managed_target(path: &Path) -> bool {
    let Ok(relative) = path.strip_prefix("/nix/store") else {
        return false;
    };
    let mut components = relative.iter();
    components
        .next()
        .is_some_and(|name| name.as_encoded_bytes().ends_with(b"-linked-specs-skills"))
        && components.as_path() == Path::new(SKILLS_SUFFIX)
}

fn install_link(link: &Path, skills: &Path) -> Result<(), Box<dyn Error>> {
    match fs::symlink_metadata(link) {
        Ok(meta) if meta.is_symlink() => {
            let old = fs::read_link(link)?;
            if !is_managed_target(&old) {
                return Err(
                    format!("refusing to replace unrelated symlink: {}", link.display()).into(),
                );
            }
            if old != skills {
                // Create the new symlink first so a failed write leaves the old
                // one intact.
                let temp = link.with_extension(format!("install-{}", std::process::id()));
                symlink(skills, &temp)?;
                if let Err(error) = fs::rename(&temp, link) {
                    let _ = fs::remove_file(&temp);
                    return Err(error.into());
                }
            }
        }
        Ok(_) => {
            return Err(format!("refusing to replace non-symlink: {}", link.display()).into());
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(link.parent().expect("skill link has a parent"))?;
            // Another shell may have installed the same target in the meantime.
            if let Err(error) = symlink(skills, link)
                && (error.kind() != io::ErrorKind::AlreadyExists || fs::read_link(link)? != skills)
            {
                return Err(error.into());
            }
        }
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn add_exclude(path: &Path) -> io::Result<()> {
    fs::create_dir_all(path.parent().expect("Git exclude path has a parent"))?;
    let existing = match fs::read(path) {
        Ok(existing) => existing,
        Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error),
    };
    if !existing
        .split(|byte| *byte == b'\n')
        .any(|line| line == EXCLUDE)
    {
        let mut file = OpenOptions::new().create(true).append(true).open(path)?;
        let mut entry = Vec::new();
        if !existing.is_empty() && !existing.ends_with(b"\n") {
            entry.push(b'\n');
        }
        entry.extend_from_slice(EXCLUDE);
        entry.push(b'\n');
        file.write_all(&entry)?;
    }
    Ok(())
}
