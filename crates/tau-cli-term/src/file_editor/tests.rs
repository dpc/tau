use super::*;

/// Literal temporary filenames, including shell syntax and spaces, must reach
/// the editor as one argument without execution or text transformation.
#[test]
fn editor_receives_literal_path_and_preserves_binary_bytes() {
    let directory = tempfile::tempdir().expect("private fixture directory");
    let path = directory.path().join("two words; $(false).bin");
    std::fs::write(&path, b"original\0\xff\r\n").expect("write original");
    let script = directory.path().join("editor");
    std::fs::write(
        &script,
        "test \"$#\" = 2 && test \"$1\" = --fixture && printf 'edited\\000\\377\\r\\n' > \"$2\"",
    )
    .expect("write editor script");
    let status = file_editor_command(&format!("sh {} --fixture", script.display()), &path)
        .status()
        .expect("run editor shell");
    assert!(status.success());
    assert_eq!(
        std::fs::read(&path).expect("read edited"),
        b"edited\0\xff\r\n"
    );
}
