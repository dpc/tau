use super::*;

/// Literal temporary filenames, including shell syntax and spaces, must reach
/// the editor as one argument without execution or text transformation.
#[test]
fn editor_receives_literal_path_and_preserves_binary_bytes() {
    let _foreground_guard = crate::bounded_command::FOREGROUND_CLAIM_TEST_LOCK
        .lock()
        .expect("foreground claim test lock");
    let directory = tempfile::tempdir().expect("private fixture directory");
    let path = directory.path().join("two words; $(false).bin");
    std::fs::write(&path, b"original\0\xff\r\n").expect("write original");
    let script = directory.path().join("editor");
    std::fs::write(
        &script,
        "test \"$#\" = 2 && test \"$1\" = --fixture && printf 'edited\\000\\377\\r\\n' > \"$2\"",
    )
    .expect("write editor script");
    let mut command = file_editor_command(&format!("sh {} --fixture", script.display()), &path);
    assert!(
        run_foreground_editor_status(&mut command)
            .expect("run editor shell")
            .success()
    );
    assert_eq!(
        std::fs::read(&path).expect("read edited"),
        b"edited\0\xff\r\n"
    );
}

#[test]
fn nonzero_editor_exit_cancels_file_edit() {
    let _foreground_guard = crate::bounded_command::FOREGROUND_CLAIM_TEST_LOCK
        .lock()
        .expect("foreground claim test lock");
    let file = tempfile::NamedTempFile::new().expect("temporary file");
    let (raw_term, handle, _input_tx) = tau_cli_term_raw::Term::new_virtual(
        80,
        24,
        "> ",
        Box::new(std::io::sink()),
        crate::CursorShape::Bar,
    );
    let (mut term, _) = HighTerm::new_for_test(raw_term, handle, vec![], crate::Theme::new(), []);
    term.external_editor = Some("false".to_owned());
    assert!(
        !term
            .edit_file(file.path())
            .expect("editor exit is not an error")
    );
}
