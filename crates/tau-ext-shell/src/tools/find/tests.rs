use std::sync as path_std_sync;

use super::*;
use crate::tools::TextMode;
use crate::truncate::MAX_OUTPUT_BYTES;

fn args(limit: CborValue) -> CborValue {
    CborValue::Map(vec![
        (
            CborValue::Text("pattern".to_owned()),
            CborValue::Text("*".to_owned()),
        ),
        (CborValue::Text("limit".to_owned()), limit),
    ])
}

fn find_request(limit: usize) -> FindRequest {
    FindRequest {
        pattern: "*".to_owned(),
        path: PathBuf::from("."),
        limit,
        display_args: "fixture".to_owned(),
    }
}

fn map_text<'a>(result: &'a CborValue, field: &str) -> Option<&'a str> {
    crate::test_output::text(result, field)
}

fn map_int(result: &CborValue, field: &str) -> Option<i64> {
    crate::test_output::int(result, field)?.try_into().ok()
}

fn map_bool(result: &CborValue, field: &str) -> Option<bool> {
    crate::test_output::boolean(result, field)
}

fn fixed_width_paths(count: usize, suffix: &str) -> Vec<String> {
    (0..count)
        .map(|index| format!("{index:03}{suffix}"))
        .collect()
}

/// Ensures find rejects wrong-typed limits instead of silently using the
/// default result cap.
#[test]
fn find_rejects_wrong_type_limit() {
    let err = run_find(TextMode::Direct, &args(CborValue::Text("10".to_owned())))
        .expect_err("string limit should be rejected");

    assert_eq!(err.explanation(), "argument `limit` must be an integer");
}

/// Ensures find rejects wrong-typed paths instead of searching the default
/// directory.
#[test]
fn find_rejects_wrong_type_path() {
    let args = CborValue::Map(vec![
        (
            CborValue::Text("pattern".to_owned()),
            CborValue::Text("*".to_owned()),
        ),
        (
            CborValue::Text("path".to_owned()),
            CborValue::Integer(1.into()),
        ),
    ]);

    let err = run_find(TextMode::Direct, &args).expect_err("integer path should be rejected");

    assert_eq!(err.explanation(), "argument `path` must be a string");
}

/// Ensures find converts the decoded UTF-8 root once, preserving both the
/// current-directory default and the existing display text.
#[test]
fn find_parse_retains_typed_root_and_display() {
    let omitted = parse_find_request(&CborValue::Map(vec![(
        CborValue::Text("pattern".to_owned()),
        CborValue::Text("*.rs".to_owned()),
    )]))
    .expect("omitted path parses");
    assert_eq!(omitted.path, PathBuf::from("."));
    assert_eq!(omitted.display_args, "*.rs in .");

    let explicit_path = "./search-root/suffix";
    let explicit = parse_find_request(&CborValue::Map(vec![
        (
            CborValue::Text("pattern".to_owned()),
            CborValue::Text("*.rs".to_owned()),
        ),
        (
            CborValue::Text("path".to_owned()),
            CborValue::Text(explicit_path.to_owned()),
        ),
    ]))
    .expect("explicit path parses");
    assert_eq!(explicit.path, PathBuf::from(explicit_path));
    assert_eq!(explicit.display_args, "*.rs in ./search-root/suffix");
}

/// Ensures find rejects non-positive limits instead of coercing them to a
/// surprising positive default.
#[test]
fn find_rejects_non_positive_limit() {
    let err = run_find(TextMode::Direct, &args(CborValue::Integer(0.into())))
        .expect_err("zero limit should be rejected");

    assert_eq!(err.explanation(), "limit must be >= 1");
}

/// Ensures find reports only the requested number of matches while still
/// detecting the sentinel match needed to add the user-visible limit
/// notice. UI match metadata must count the same limited records as the raw
/// result, not the sentinel or notice lines.
#[test]
fn find_limit_bounds_collected_matches() {
    let tempdir = tempfile::TempDir::new().expect("tempdir");
    for name in ["alpha.txt", "beta.txt", "gamma.txt"] {
        std::fs::write(tempdir.path().join(name), "x").expect("write file");
    }
    let args = CborValue::Map(vec![
        (
            CborValue::Text("pattern".to_owned()),
            CborValue::Text("*.txt".to_owned()),
        ),
        (
            CborValue::Text("path".to_owned()),
            CborValue::Text(tempdir.path().display().to_string()),
        ),
        (
            CborValue::Text("limit".to_owned()),
            CborValue::Integer(1.into()),
        ),
    ]);

    let tool_output = run_find(TextMode::Direct, &args).expect("find");
    assert_eq!(tool_output.display.stats.matches, Some(1));
    let result = tool_output.result;
    let output = map_text(&result, "output").expect("output");
    let matches = map_int(&result, "matches").expect("matches");
    let limit_reached = map_bool(&result, "limit_reached") == Some(true);

    assert_eq!(
        output.lines().take_while(|line| !line.is_empty()).count(),
        1
    );
    assert_eq!(matches, 1);
    assert!(limit_reached);
    assert!(output.contains("1 results limit reached"));
    assert_eq!(map_bool(&result, "truncated"), None);
    assert_eq!(map_text(&result, "full_output_path"), None);
    assert_eq!(map_bool(&result, "saved_output_unavailable"), None);
}

/// Ensures large caller limits cannot force collection far beyond the
/// documented display cap before final output truncation.
#[test]
fn find_rejects_limit_above_output_cap() {
    let err = run_find(
        TextMode::Direct,
        &args(CborValue::Integer((MAX_FIND_LIMIT as i64 + 1).into())),
    )
    .expect_err("limit over cap");

    assert_eq!(
        err.explanation(),
        format!("limit must be <= {MAX_FIND_LIMIT}")
    );
}

/// Ensures max-limit notices do not suggest limits that argument parsing
/// rejects.
#[test]
fn find_max_limit_notice_asks_to_refine() {
    let notice = limit_reached_notice(MAX_FIND_LIMIT);

    assert!(notice.contains("Maximum limit reached"));
    assert!(!notice.contains(&format!("limit={}", MAX_FIND_LIMIT * 2)));
}

/// Ensures find observes cancellation before starting traversal through the
/// cancellable tool path.
#[test]
fn find_cancellable_stops_on_early_cancel_request() {
    let tempdir = tempfile::TempDir::new().expect("tempdir");
    std::fs::write(tempdir.path().join("alpha.txt"), "x").expect("write file");
    let args = CborValue::Map(vec![
        (
            CborValue::Text("pattern".to_owned()),
            CborValue::Text("*.txt".to_owned()),
        ),
        (
            CborValue::Text("path".to_owned()),
            CborValue::Text(tempdir.path().display().to_string()),
        ),
    ]);
    let (cancel_tx, cancel_rx) = path_std_sync::mpsc::channel();
    cancel_tx.send(()).expect("send cancel");

    let result =
        run_find_cancellable(TextMode::Direct, &args, Some(&cancel_rx)).expect("find result");

    assert!(matches!(result, CancellableToolRun::Cancelled));
}

/// Ensures active find traversal checks cancellation between walked
/// entries, so a running search has a deterministic path to stop before
/// the whole tree has been visited.
#[test]
fn find_collect_stops_when_cancelled_during_traversal() {
    let tempdir = tempfile::TempDir::new().expect("tempdir");
    std::fs::write(tempdir.path().join("alpha.txt"), "x").expect("write alpha");
    std::fs::write(tempdir.path().join("beta.txt"), "x").expect("write beta");
    let request = FindRequest {
        pattern: "*.txt".to_owned(),
        path: tempdir.path().to_owned(),
        limit: DEFAULT_FIND_LIMIT,
        display_args: "test".to_owned(),
    };
    let search = prepare_find_search(&request).expect("search");
    let mut checks = 0usize;

    let result = collect_find_matches(&search, &mut || {
        checks += 1;
        1 < checks
    })
    .expect("find collection");

    assert!(result.is_none());
}

/// Protects find output from path line injection by escaping control
/// characters before rendering file names as one logical record per line.
#[test]
fn find_escapes_control_characters_in_paths() {
    let tempdir = tempfile::TempDir::new().expect("tempdir");
    std::fs::write(tempdir.path().join("line\nbreak.txt"), "x").expect("write file");
    let args = CborValue::Map(vec![
        (
            CborValue::Text("pattern".to_owned()),
            CborValue::Text("*.txt".to_owned()),
        ),
        (
            CborValue::Text("path".to_owned()),
            CborValue::Text(tempdir.path().display().to_string()),
        ),
    ]);

    let result = run_find(TextMode::Direct, &args).expect("find").result;
    let output = map_text(&result, "output").expect("output");

    assert_eq!(output, "line\\nbreak.txt");
}
/// Ensures a result-limit notice that causes the visible budget overflow
/// rerenders whole records, reports exact native totals, and saves the original
/// selected records rather than a notice or sentinel.
#[test]
fn find_notice_overflow_preserves_whole_records_and_exact_blob() {
    let matches = fixed_width_paths(101, &"x".repeat(98));
    let selected = matches[..100].to_vec();
    let full_output = selected.join("\n");
    assert_eq!(full_output.len(), 10_199);

    let rendered = render_find_output(TextMode::Direct, find_request(100), matches).result;
    let output = map_text(&rendered, "output").expect("output");
    let visible_records = output
        .split_once("\n\n[")
        .expect("notices")
        .0
        .lines()
        .collect::<Vec<_>>();

    assert!(output.len() <= MAX_OUTPUT_BYTES);
    assert!(output.contains("100 results limit reached"));
    assert!(output.contains("10 KiB/2000 line visible output limit reached."));
    assert!(visible_records.iter().all(|record| {
        *record == "(truncated)" || selected.iter().any(|selected| selected == record)
    }));
    assert_eq!(map_int(&rendered, "matches"), Some(100));
    assert_eq!(map_bool(&rendered, "limit_reached"), Some(true));
    assert_eq!(map_bool(&rendered, "truncated"), Some(true));
    assert_eq!(map_int(&rendered, "total_lines"), Some(100));
    assert_eq!(map_int(&rendered, "total_bytes"), Some(10_199));

    if let Some(path) = map_text(&rendered, "full_output_path") {
        assert_eq!(
            std::fs::read_to_string(path).expect("saved find output"),
            full_output
        );
    } else {
        assert_eq!(map_bool(&rendered, "saved_output_unavailable"), Some(true));
    }
}

/// Ensures the same 10,199-byte selected records remain unchanged when no
/// sentinel requires a result-limit notice.
#[test]
fn find_native_output_at_notice_boundary_fits_without_sentinel() {
    let matches = fixed_width_paths(100, &"x".repeat(98));
    let expected = matches.join("\n");

    let rendered = render_find_output(TextMode::Direct, find_request(100), matches).result;

    assert_eq!(map_text(&rendered, "output"), Some(expected.as_str()));
    assert_eq!(map_bool(&rendered, "limit_reached"), None);
    assert_eq!(map_bool(&rendered, "truncated"), None);
    assert_eq!(map_text(&rendered, "full_output_path"), None);
}

/// A space in an omitted pathname must not turn its first word into a prefix.
#[test]
fn find_overflow_marks_spaced_path_without_partial_name() {
    let mut matches = fixed_width_paths(99, &"x".repeat(98));
    let visible_paths = matches.join("\n");
    matches.push(format!("z {}", "y".repeat(198)));
    let expected = matches.join("\n");
    assert!(MAX_OUTPUT_BYTES < expected.len());

    let rendered = render_find_output(TextMode::Direct, find_request(100), matches).result;
    let output = map_text(&rendered, "output").expect("output");
    let (records, _) = output.split_once("\n\n[").expect("visible limit notice");
    assert_eq!(records, format!("{visible_paths}\n(truncated)"));
    assert_eq!(map_bool(&rendered, "truncated"), Some(true));
    if let Some(path) = map_text(&rendered, "full_output_path") {
        assert_eq!(
            std::fs::read_to_string(path).expect("saved find output"),
            expected
        );
    } else {
        assert_eq!(map_bool(&rendered, "saved_output_unavailable"), Some(true));
    }
}

/// Ensures records that already exceed the native cap are rerendered from the
/// originals after both notices are known, with honest recovery metadata.
#[test]
fn find_preexisting_overflow_preserves_native_recovery_output() {
    let matches = fixed_width_paths(101, &"x".repeat(118));
    let expected = matches[..100].join("\n");
    assert!(MAX_OUTPUT_BYTES < expected.len());

    let rendered = render_find_output(TextMode::Direct, find_request(100), matches).result;
    let output = map_text(&rendered, "output").expect("output");

    assert!(output.len() <= MAX_OUTPUT_BYTES);
    assert!(output.contains("100 results limit reached"));
    assert!(output.contains("10 KiB/2000 line visible output limit reached."));
    assert_eq!(map_bool(&rendered, "truncated"), Some(true));
    assert_eq!(
        map_int(&rendered, "total_bytes"),
        Some(expected.len() as i64)
    );
    if let Some(path) = map_text(&rendered, "full_output_path") {
        assert_eq!(
            std::fs::read_to_string(path).expect("saved find output"),
            expected
        );
    } else {
        assert_eq!(map_bool(&rendered, "saved_output_unavailable"), Some(true));
    }
}

/// Ensures notice budgeting never cuts a multibyte pathname at a UTF-8
/// boundary or fabricates a partial logical record.
#[test]
fn find_notice_overflow_preserves_multibyte_record_boundaries() {
    let matches = fixed_width_paths(101, &"é".repeat(49));
    let selected = matches[..100].to_vec();
    assert_eq!(selected.join("\n").len(), 10_199);

    let rendered = render_find_output(TextMode::Direct, find_request(100), matches).result;
    let output = map_text(&rendered, "output").expect("output");
    let visible_records = output
        .split_once("\n\n[")
        .expect("notices")
        .0
        .lines()
        .collect::<Vec<_>>();

    assert!(output.len() <= MAX_OUTPUT_BYTES);
    assert!(visible_records.iter().all(|record| {
        *record == "(truncated)" || selected.iter().any(|selected| selected == record)
    }));
    assert_eq!(map_bool(&rendered, "truncated"), Some(true));
}

#[test]
fn exec_text_find_reserves_notice_and_saves_only_requested_paths() {
    let suffix = "é".repeat(509) + "x";
    let matches = (0..1025)
        .map(|i| format!("{i:04}{suffix}"))
        .collect::<Vec<_>>();
    let expected = matches[..1024].join("\n");
    assert_eq!(expected.len(), tau_proto::MAX_EXEC_CAPTURE_BYTES - 1);
    let result = render_find_output(TextMode::Exec, find_request(1024), matches).result;
    let body = map_text(&result, "output").expect("selected paths");
    assert!(body.len() <= tau_proto::MAX_EXEC_CAPTURE_BYTES);
    let (paths, notice) = body.split_once("\n\n[").expect("notice");
    let available = tau_proto::MAX_EXEC_CAPTURE_BYTES - "\n\n[".len() - notice.len();
    // Each path consumes 1023 bytes and one separator except the last.
    let count = (available + 1) / 1024;
    assert_eq!(paths, &expected[..count * 1024 - 1]);
    assert!(notice.contains("1024 results limit reached"));
    let path = map_text(&result, "full_output_path").expect("saved path");
    assert!(notice.contains(path));
    assert_eq!(
        std::fs::read_to_string(path).expect("saved artifact"),
        expected
    );
}
