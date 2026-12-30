use super::*;

/// Ensures provider waiting retains the approved thirty-second absolute cap.
#[test]
fn provider_wait_uses_absolute_cap() {
    let start = Instant::now();
    let deadline = SessionInitDeadline::new(start);
    let cap = start + Duration::from_secs(30);

    assert_eq!(deadline.next_deadline(), cap);
    assert!(!deadline.expired(cap - Duration::from_nanos(1)));
    assert!(deadline.expired(cap));
}
