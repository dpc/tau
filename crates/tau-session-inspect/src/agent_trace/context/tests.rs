use super::*;

#[test]
fn context_row_preserves_writer_failure() {
    let mut full = &mut [0_u8; 0][..];
    assert!(matches!(row(&mut full, json!({"record_type":"header"})),
        Err(InspectError::Io(error)) if error.kind() == std::io::ErrorKind::WriteZero));
}
