use super::split_trailer;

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
        format!("tau-status: done - {}", "λ".repeat(81)),
    ] {
        assert!(split_trailer(&body, 0).is_none(), "{body:?}");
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
        let (body, trailer) = split_trailer(&body, 0).expect("valid trailer");
        assert_eq!(body, expected);
        assert_eq!(trailer.report().title(), "Built λ");
    }
}
