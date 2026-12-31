use std::path::Path;

use super::*;
use crate::tools::TextMode;
use crate::tools::find::render_path;
use crate::truncate::MAX_OUTPUT_BYTES;

fn search_file(
    bytes: &[u8],
    pattern: &str,
    extra: &[(&str, CborValue)],
) -> Result<ToolOutput, ToolFailure> {
    let tempdir = tempfile::TempDir::new().expect("tempdir");
    let file = tempdir.path().join("input.txt");
    std::fs::write(&file, bytes).expect("write");
    let mut entries = vec![
        (
            CborValue::Text("pattern".into()),
            CborValue::Text(pattern.into()),
        ),
        (
            CborValue::Text("path".into()),
            CborValue::Text(file.to_string_lossy().into_owned()),
        ),
    ];
    entries.extend(
        extra
            .iter()
            .map(|(key, value)| (CborValue::Text((*key).into()), value.clone())),
    );
    run_grep(TextMode::Direct, &CborValue::Map(entries))
}

fn result_text(output: &ToolOutput) -> &str {
    crate::test_output::text(&output.result, "output").expect("output body")
}

fn search_dir(
    path: &Path,
    pattern: &str,
    extra: &[(&str, CborValue)],
) -> Result<ToolOutput, ToolFailure> {
    let mut entries = vec![
        (
            CborValue::Text("pattern".into()),
            CborValue::Text(pattern.into()),
        ),
        (
            CborValue::Text("path".into()),
            CborValue::Text(path.to_string_lossy().into_owned()),
        ),
    ];
    entries.extend(
        extra
            .iter()
            .map(|(key, value)| (CborValue::Text((*key).into()), value.clone())),
    );
    run_grep(TextMode::Direct, &CborValue::Map(entries))
}

/// Recursion includes hidden files, respects ignore rules and permits a
/// positive override to unignore a specific file.
#[test]
fn grep_library_ignore_hidden_and_override() {
    let td = tempfile::TempDir::new().expect("tempdir");
    std::fs::write(td.path().join(".hidden"), b"needle\n").expect("hidden");
    std::fs::write(td.path().join(".ignore"), b"ignored.txt\n").expect("ignore rule");
    std::fs::write(td.path().join("ignored.txt"), b"needle\n").expect("ignored");
    let default = search_dir(td.path(), "needle", &[]).expect("default search");
    assert_eq!(default.display.stats.matches, Some(1));
    let overridden = search_dir(
        td.path(),
        "needle",
        &[("glob", CborValue::Text("**/ignored.txt".into()))],
    )
    .expect("override");
    assert_eq!(overridden.display.stats.matches, Some(1));
    assert!(result_text(&overridden).contains("ignored.txt"));
    let excluded = search_dir(
        td.path(),
        "needle",
        &[("glob", CborValue::Text("!**/.hidden".into()))],
    )
    .expect("negative override");
    assert_eq!(excluded.display.stats.matches, Some(0));
    let explicit =
        search_dir(&td.path().join("ignored.txt"), "needle", &[]).expect("explicit ignored file");
    assert_eq!(explicit.display.stats.matches, Some(1));
}

/// Ripgrep-specific ignore files outrank ordinary `.ignore` and a positive
/// override can still explicitly select a path excluded by `.rgignore`.
#[test]
fn grep_library_rgignore_precedence() {
    let td = tempfile::TempDir::new().expect("tempdir");
    std::fs::write(td.path().join(".ignore"), b"allowed.txt\n").expect(".ignore");
    std::fs::write(td.path().join(".rgignore"), b"!allowed.txt\nblocked.txt\n").expect(".rgignore");
    std::fs::write(td.path().join("allowed.txt"), b"needle\n").expect("allowed");
    std::fs::write(td.path().join("blocked.txt"), b"needle\n").expect("blocked");
    let default = search_dir(td.path(), "needle", &[]).expect("default");
    assert_eq!(default.display.stats.matches, Some(1));
    assert!(result_text(&default).contains("allowed.txt"));
    let overridden = search_dir(
        td.path(),
        "needle",
        &[("glob", CborValue::Text("**/blocked.txt".into()))],
    )
    .expect("override .rgignore");
    assert_eq!(overridden.display.stats.matches, Some(1));
    assert!(result_text(&overridden).contains("blocked.txt"));
}

/// Reject special roots before opening them, but allow explicit regular-file
/// symlinks.
#[cfg(unix)]
#[test]
fn grep_library_regular_file_policy() {
    use std::os::unix::fs::symlink;
    use std::os::unix::net::UnixListener;
    let td = tempfile::TempDir::new().expect("tempdir");
    let file = td.path().join("file");
    std::fs::write(&file, b"needle\n").expect("file");
    let link = td.path().join("link");
    symlink(&file, &link).expect("symlink");
    assert_eq!(
        search_dir(&link, "needle", &[])
            .expect("explicit symlink")
            .display
            .stats
            .matches,
        Some(1)
    );
    let dir = search_dir(td.path(), "needle", &[]).expect("recursive");
    assert_eq!(dir.display.stats.matches, Some(1));
    let socket = td.path().join("socket");
    let _listener = UnixListener::bind(&socket).expect("socket");
    let error = search_dir(&socket, "needle", &[]).expect_err("reject socket");
    assert!(error.explanation().contains("regular file or directory"));
}

/// Keeps fixed-string defaults distinct from opt-in regex and Unicode folding.
#[test]
fn grep_library_pattern_modes_and_unicode() {
    let literal = search_file(b"a.*\naZZ\n", "a.*", &[]).expect("literal");
    assert_eq!(literal.display.stats.matches, Some(1));
    assert!(result_text(&literal).contains("1:a.*"));
    let regex =
        search_file(b"a.*\naZZ\n", "^a.+$", &[("regex", CborValue::Bool(true))]).expect("regex");
    assert_eq!(regex.display.stats.matches, Some(2));
    let fold = search_file(
        "ÉTÉ\n".as_bytes(),
        "été",
        &[("ignoreCase", CborValue::Bool(true))],
    )
    .expect("unicode fold");
    assert_eq!(fold.display.stats.matches, Some(1));
    assert!(
        search_file(b"a\n", "(?=a)", &[("regex", CborValue::Bool(true))]).is_err(),
        "unsupported regex syntax must fail, not report no matches"
    );
}

/// The extra match proves truncation; exactly the requested count does not.
#[test]
fn grep_library_limit_uses_extra_match_sentinel() {
    let limit = [("limit", CborValue::Integer(1.into()))];
    let exact = search_file(b"x\n", "x", &limit).expect("exact");
    assert!(!result_text(&exact).contains("matches limit reached"));
    let extra = search_file(b"x\ncontext\nx\n", "x", &limit).expect("extra");
    assert_eq!(extra.display.stats.matches, Some(1));
    assert!(result_text(&extra).contains("matches limit reached"));
    assert!(!result_text(&extra).contains("3:x"));
}

/// A global limit crosses file boundaries without rendering a dangling heading
/// for a second file's unrendered sentinel match.
#[test]
fn grep_library_limit_across_files() {
    let td = tempfile::TempDir::new().expect("tempdir");
    let options = [
        ("limit", CborValue::Integer(1.into())),
        ("context", CborValue::Integer(1.into())),
    ];
    for name in ["first", "second"] {
        std::fs::write(td.path().join(name), b"intro\nx\ntail\n").expect("write");
    }
    let output = search_dir(td.path(), "x", &options).expect("search");
    let text = result_text(&output);
    assert_eq!(text.matches("1-intro").count(), 1);
    assert!(text.contains("2:x\n3-tail"));
    assert_eq!(output.display.stats.matches, Some(1));
    assert!(result_text(&output).contains("matches limit reached"));
    let headings = result_text(&output)
        .lines()
        .filter(|line| line.ends_with("/first") || line.ends_with("/second"))
        .count();
    assert_eq!(headings, 1);

    let output = search_file(b"x\ntail\ngap\nintro\nx\n", "x", &options).expect("search");
    let text = result_text(&output);
    assert!(text.contains("1:x\n2-tail"));
    assert!(!text.contains("intro"));
    assert!(text.contains("matches limit reached"));
}

/// BOM decoding, CRLF display, invalid text, and explicit-file NUL conversion
/// must preserve the old line-oriented presentation without JSON transport.
#[test]
fn grep_library_decoding_and_binary() {
    let utf16 =
        search_file(&[0xff, 0xfe, b'x', 0, b'\r', 0, b'\n', 0], "x", &[]).expect("UTF-16 BOM");
    assert!(
        result_text(&utf16).contains("1:x"),
        "{:?}",
        result_text(&utf16)
    );
    assert!(!result_text(&utf16).contains("1:x\r"));
    let invalid = search_file(b"x\xff\n", "x", &[]).expect("invalid bytes");
    assert!(result_text(&invalid).contains("1:x�"));
    let binary = search_file(b"a\0x\n", "x", &[]).expect("explicit binary file");
    assert_eq!(binary.display.stats.matches, Some(1));
    let bare_cr = search_file(b"x\r", "x", &[]).expect("lone CR");
    assert!(
        result_text(&bare_cr).contains("1:x\r"),
        "{:?}",
        result_text(&bare_cr)
    );
}

/// Invalid globs and over-budget lines fail rather than silently producing
/// partial results.
#[test]
fn grep_library_invalid_glob_and_heap_limit() {
    assert!(search_file(b"x\n", "x", &[("glob", CborValue::Text("[".into()))]).is_err());
    let enormous = vec![b'x'; 16 * 1024 * 1024 + 1];
    let err = search_file(&enormous, "x", &[]).expect_err("search heap bound");
    assert!(
        err.explanation().contains("resource") || err.explanation().contains("heap"),
        "{err:?}"
    );
}

fn args(extra: (&str, CborValue)) -> CborValue {
    CborValue::Map(vec![
        (
            CborValue::Text("pattern".to_owned()),
            CborValue::Text("needle".to_owned()),
        ),
        (CborValue::Text(extra.0.to_owned()), extra.1),
    ])
}

/// Defaults to a literal pattern and current-directory search.
#[test]
fn grep_pattern_defaults() {
    let options = GrepOptions::parse(&CborValue::Map(vec![(
        CborValue::Text("pattern".into()),
        CborValue::Text("a.*".into()),
    )]))
    .expect("parse");
    assert!(matches!(options.pattern, GrepPattern::Literal(_)));
    assert_eq!(options.search_path(), Path::new("."));
}

/// Ensures grep rejects wrong-typed path/glob instead of searching the
/// default directory or dropping the glob.
#[test]
fn grep_rejects_wrong_type_optional_strings() {
    let path_err = run_grep(
        TextMode::Direct,
        &args(("path", CborValue::Integer(1.into()))),
    )
    .expect_err("integer path should be rejected");
    let glob_err = run_grep(
        TextMode::Direct,
        &args(("glob", CborValue::Integer(1.into()))),
    )
    .expect_err("integer glob should be rejected");

    assert_eq!(path_err.explanation(), "argument `path` must be a string");
    assert_eq!(glob_err.explanation(), "argument `glob` must be a string");
}

/// Ensures grep rejects wrong-typed optional integers before spawning rg,
/// giving callers an actionable argument error.
#[test]
fn grep_rejects_wrong_type_limit() {
    let err = run_grep(
        TextMode::Direct,
        &args(("limit", CborValue::Text("10".to_owned()))),
    )
    .expect_err("string limit should be rejected");

    assert_eq!(err.explanation(), "argument `limit` must be an integer");
}

/// Ensures grep rejects negative context instead of silently coercing it to
/// zero context lines.
#[test]
fn grep_rejects_negative_context() {
    let err = run_grep(
        TextMode::Direct,
        &args(("context", CborValue::Integer((-1).into()))),
    )
    .expect_err("negative context should be rejected");

    assert_eq!(err.explanation(), "context must be >= 0");
}

/// Ensures grep rejects zero limits instead of silently increasing them to
/// one match.
#[test]
fn grep_rejects_zero_limit() {
    let err = run_grep(
        TextMode::Direct,
        &args(("limit", CborValue::Integer(0.into()))),
    )
    .expect_err("zero limit should be rejected");

    assert_eq!(err.explanation(), "limit must be >= 1");
}

/// Ensures large caller limits cannot force large pre-truncation result
/// vectors beyond the documented display capacity.
#[test]
fn grep_rejects_limit_above_output_cap() {
    let err = run_grep(
        TextMode::Direct,
        &args((
            "limit",
            CborValue::Integer((MAX_GREP_LIMIT as i64 + 1).into()),
        )),
    )
    .expect_err("limit over cap");

    assert_eq!(
        err.explanation(),
        format!("limit must be <= {MAX_GREP_LIMIT}")
    );
}

/// Ensures max-limit notices do not recommend rejected larger limits.
#[test]
fn grep_max_limit_notice_asks_to_refine() {
    let notice = limit_reached_notice(MAX_GREP_LIMIT);

    assert!(notice.contains("Maximum limit reached"));
    assert!(!notice.contains(&format!("limit={}", MAX_GREP_LIMIT * 2)));
}

/// Ensures large context requests cannot multiply each match into an
/// unbounded number of rendered JSON records before final truncation.
#[test]
fn grep_rejects_context_above_cap() {
    let err = run_grep(
        TextMode::Direct,
        &args((
            "context",
            CborValue::Integer((MAX_GREP_CONTEXT as i64 + 1).into()),
        )),
    )
    .expect_err("context over cap");

    assert_eq!(
        err.explanation(),
        format!("context must be <= {MAX_GREP_CONTEXT}")
    );
}
/// Ensures an early cancellation request takes the cancellable grep path
/// and reports cancellation rather than a normal grep result.
#[test]
fn grep_cancellable_stops_on_early_cancel_request() {
    let tempdir = tempfile::TempDir::new().expect("tempdir");
    std::fs::write(tempdir.path().join("alpha.txt"), "needle").expect("write file");
    let args = CborValue::Map(vec![
        (
            CborValue::Text("pattern".to_owned()),
            CborValue::Text("needle".to_owned()),
        ),
        (
            CborValue::Text("path".to_owned()),
            CborValue::Text(tempdir.path().display().to_string()),
        ),
    ]);
    let (cancel_tx, cancel_rx) = mpsc::channel();
    cancel_tx.send(()).expect("send cancel");

    let result =
        run_grep_cancellable(TextMode::Direct, &args, Some(cancel_rx)).expect("grep result");

    assert!(matches!(result, CancellableToolRun::Cancelled));
}

/// Ensures grep long-line shortening preserves the line number prefix
/// instead of replacing the whole rendered match with a marker.
#[test]
fn grep_long_line_truncation_preserves_location_prefix() {
    let (line, truncated) = render_grep_line(42, ':', &"x".repeat(1000));

    assert!(truncated);
    assert!(line.starts_with("42:"), "line was {line:?}");
    assert!(line.ends_with('…'));
    assert!(line.len() <= GREP_MAX_LINE_LENGTH);
}

/// Ensures over-long path headings are capped at the display budget with an
/// ellipsis, matching how match body lines are truncated, so every rendered
/// line stays within `GREP_MAX_LINE_LENGTH`.
#[test]
fn grep_heading_caps_overlong_path() {
    let long_path = format!("{}pad", "p".repeat(GREP_MAX_LINE_LENGTH));
    let (heading, truncated) = render_grep_heading(&long_path);
    assert!(truncated);
    assert!(heading.ends_with('…'));
    assert!(heading.len() <= GREP_MAX_LINE_LENGTH);
}

/// The result-limit notice alone can force a native output omission. Preserve
/// complete preview records and make the selected matches recoverable.
#[test]
fn grep_notice_overflow_preserves_whole_records_and_saved_output() {
    use crate::test_output::{boolean, int, text};

    let td = tempfile::TempDir::new().expect("tempdir");
    let path = td.path().join("input.txt");
    let heading = render_path(&path);
    let target_bytes = 10_200;
    let number_bytes: usize = (1..=100).map(|i| format!("\n{i}:").len()).sum();
    let text_bytes = target_bytes - heading.len() - number_bytes;
    let matches: Vec<_> = (0..100)
        .map(|i| {
            let len = text_bytes / 100 + usize::from(i < text_bytes % 100);
            format!("hit {}", "x".repeat(len - "hit ".len()))
        })
        .collect();
    let selected = std::iter::once(heading)
        .chain(
            matches
                .iter()
                .enumerate()
                .map(|(i, line)| format!("{}:{line}", i + 1)),
        )
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(selected.len(), target_bytes);
    let args = [("limit", CborValue::Integer(100.into()))];
    let content = matches.join("\n");
    std::fs::write(&path, &content).expect("write selected matches");

    let exact = search_dir(&path, "hit", &args).expect("no extra match");
    assert_eq!(result_text(&exact), selected);
    assert_eq!(boolean(&exact.result, "truncated"), None);

    std::fs::write(&path, format!("{content}\nhit sentinel\n")).expect("add sentinel");
    let output = search_dir(&path, "hit", &args).expect("extra match");
    let body = result_text(&output);
    let (records, notices) = body.split_once("\n\n[").expect("notices");
    let expected_prefix = selected.rsplit_once('\n').expect("last match").0;
    assert_eq!(records, format!("{expected_prefix}\n(truncated)"));
    assert!(body.len() <= MAX_OUTPUT_BYTES);
    assert!(notices.contains("100 matches limit reached"));
    assert!(notices.contains("10 KiB visible output limit reached."));
    assert_eq!(boolean(&output.result, "truncated"), Some(true));
    assert_eq!(int(&output.result, "total_lines"), Some(101));
    assert_eq!(
        int(&output.result, "total_bytes"),
        Some(target_bytes as i128)
    );
    assert_eq!(output.display.stats.matches, Some(100));
    assert!(
        output
            .display
            .info_chips
            .iter()
            .any(|chip| chip == "truncated")
    );
    if let Some(path) = text(&output.result, "full_output_path") {
        assert_eq!(
            std::fs::read_to_string(path).expect("saved grep output"),
            selected
        );
    } else {
        assert_eq!(
            boolean(&output.result, "saved_output_unavailable"),
            Some(true)
        );
    }
}
