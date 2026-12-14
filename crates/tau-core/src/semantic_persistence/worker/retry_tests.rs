use super::{Duration, FrameRetry, Instant, RETRY_DELAY, RetryCause};

/// Simulate sustained failures through saturation without sleeping for seconds.
#[test]
fn rollback_deadlines_cap_and_restart_after_an_open_error() {
    let mut now = Instant::now();
    let mut previous = None;
    for millis in [25, 50, 100, 200, 400, 800, 1000, 1000] {
        let retry = FrameRetry::schedule(previous.as_ref(), RetryCause::RolledBack, now);
        assert_eq!(retry.at, now + Duration::from_millis(millis));
        now = retry.at;
        previous = Some(retry);
    }
    let open = FrameRetry::schedule(previous.as_ref(), RetryCause::Preparation, now);
    assert_eq!(open.at, now + RETRY_DELAY);
    let retry = FrameRetry::schedule(Some(&open), RetryCause::RolledBack, open.at);
    assert_eq!(retry.at, open.at + Duration::from_millis(25));
}
