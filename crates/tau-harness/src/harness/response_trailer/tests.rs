use super::trailer_lines;

#[test]
fn final_response_trailer_requires_a_valid_standalone_last_line() {
    let control = "tau-status: done - Built λ";
    for body in [
        format!("> {control}"),
        format!("    {control}"),
        format!("`{control}`"),
        format!("{control}\nHere's the example."),
        format!("````rust\n```\n{control}"),
        format!("  ~~~md\n~~~ not a close\n{control}"),
        "tau-other: done - Unknown".into(),
        "tau-status: unknown - Nope".into(),
        "tau-status: done - ".into(),
        "tau-status: done - Bad\u{7}label".into(),
        "tau-request-attention: Example\u{2063}\u{1}".into(),
        format!("tau-status: done - {}\u{2063}\u{1}", "λ".repeat(81)),
    ] {
        assert!(trailer_lines(&body, 0).is_empty(), "{body:?}");
    }
    for (body, expected) in [
        (control.to_owned(), ""),
        (format!(" \n\n{control}\r\n \n"), ""),
        (format!("Finished.\r\n{control}"), "Finished."),
        (
            format!("~~~\nexample\n~~~~\n{control}"),
            "~~~\nexample\n~~~~",
        ),
    ] {
        let [(offset, trailer)] = &trailer_lines(&body, 0)[..] else {
            panic!("expected one trailer")
        };
        assert_eq!(body[..*offset].trim_end(), expected);
        assert_eq!(trailer.report().expect("parsed status").title(), "Built λ");
    }
}
