use clap::{Arg, ArgAction, ArgGroup, Command};

fn synopsis(group: ArgGroup) -> String {
    let command = Command::new("demo")
        .disable_help_flag(true)
        .arg(Arg::new("file"))
        .arg(Arg::new("fast").long("fast").action(ArgAction::SetTrue))
        .arg(Arg::new("slow").long("slow"))
        .arg(
            Arg::new("verbose")
                .short('v')
                .long("verbose")
                .action(ArgAction::Count),
        )
        .arg(Arg::new("config").long("config").required(true))
        .group(group);
    let mut buf = Vec::new();
    clap_mangen::Man::new(command).render(&mut buf).unwrap();
    let text = String::from_utf8(buf).unwrap();
    let line = text
        .split_once(".SH SYNOPSIS\n")
        .unwrap()
        .1
        .lines()
        .next()
        .unwrap();
    line.trim().replace("\\-", "-")
}

#[test]
fn alternatives() {
    let group = ArgGroup::new("mode").args(["slow", "fast"]);
    let actual = synopsis(group.clone().required(true));
    assert!(
        actual.contains(r"<\fB--config\fR> <\fB--slow\fR|\fB--fast\fR>"),
        "{actual}"
    );
    assert_eq!(actual.matches("--fast").count(), 1);
    assert_eq!(actual.matches("--slow").count(), 1);
    let optional = synopsis(group);
    assert!(
        optional.contains(r"[\fB--fast\fR] [\fB--slow\fR]"),
        "{optional}"
    );
}

#[test]
fn mixed() {
    let actual = synopsis(
        ArgGroup::new("source")
            .args(["file", "slow"])
            .required(true),
    );
    assert!(actual.contains(r"<\fIfile\fR|\fB--slow\fR>"), "{actual}");
    assert_eq!(actual.matches("file").count(), 1);
}

#[test]
fn single() {
    let actual = synopsis(ArgGroup::new("level").arg("verbose").required(true));
    assert!(actual.contains(r"<\fB--verbose\fR...>"), "{actual}");
}
