use std::time::{Duration, Instant};

use tau_config::settings::NotificationDeliveryPolicy;

use super::{DeliveryDeadlineKind, DeliverySchedule};

fn policy(idle_ms: u64, wait_any_ms: u64, wait_tool_ms: u64) -> NotificationDeliveryPolicy {
    NotificationDeliveryPolicy::from_millis(idle_ms, wait_any_ms, wait_tool_ms)
        .expect("valid policy")
}

/// State changes select immutable deadlines from the original admission cut.
#[test]
fn state_changes_do_not_reset_delivery_deadlines() {
    let admitted = Instant::now();
    let mut schedule = DeliverySchedule::new(admitted, policy(10, 20, 30)).expect("clock range");

    assert!(!schedule.mark_ready_at(
        DeliveryDeadlineKind::WaitTool,
        admitted + Duration::from_millis(20),
    ));
    assert!(schedule.mark_ready_at(
        DeliveryDeadlineKind::Idle,
        admitted + Duration::from_millis(20),
    ));
    assert!(schedule.is_ready_at(DeliveryDeadlineKind::WaitTool, admitted));
}

/// Equality is a valid deadline and readiness remains sticky afterward.
#[test]
fn equality_marks_delivery_ready_once() {
    let admitted = Instant::now();
    let mut schedule = DeliverySchedule::new(admitted, policy(5, 5, 5)).expect("clock range");
    let deadline = admitted + Duration::from_millis(5);

    assert!(schedule.mark_ready_at(DeliveryDeadlineKind::WaitAny, deadline));
    assert!(!schedule.mark_ready_at(DeliveryDeadlineKind::WaitTool, deadline));
    assert!(schedule.is_ready_at(DeliveryDeadlineKind::Idle, admitted));
}

/// Explicit advice replaces every class delay; omission still uses defaults.
#[test]
fn source_advice_replaces_defaults_at_receipt() {
    let receipt = Instant::now();
    let defaults = policy(0, 5, 20);
    let omitted = DeliverySchedule::advised(receipt, None, defaults)
        .expect("valid defaults")
        .expect("nonuniform defaults");
    assert_eq!(omitted.deadline(DeliveryDeadlineKind::Idle), Some(receipt));
    let finite = DeliverySchedule::advised(receipt, Some(Duration::from_secs(60)), defaults)
        .expect("valid advice")
        .expect("finite schedule");
    for kind in [
        DeliveryDeadlineKind::Idle,
        DeliveryDeadlineKind::WaitAny,
        DeliveryDeadlineKind::WaitTool,
    ] {
        assert_eq!(
            finite.deadline(kind),
            Some(receipt + Duration::from_secs(60))
        );
    }
    let zero = DeliverySchedule::advised(receipt, Some(Duration::ZERO), defaults)
        .expect("zero")
        .expect("schedule");
    assert!(zero.is_ready_at(DeliveryDeadlineKind::Idle, receipt));
}

/// MAX bypasses clock arithmetic, while overflowing finite advice stays
/// invalid.
#[test]
fn pull_only_is_not_an_overflowed_finite_deadline() {
    let receipt = Instant::now();
    let mut passive = DeliverySchedule::advised(receipt, Some(Duration::MAX), policy(0, 0, 0))
        .expect("MAX is a sentinel")
        .expect("passive schedule");
    for kind in [
        DeliveryDeadlineKind::Idle,
        DeliveryDeadlineKind::WaitAny,
        DeliveryDeadlineKind::WaitTool,
        DeliveryDeadlineKind::Unavailable,
    ] {
        assert_eq!(passive.deadline(kind), None);
        assert!(!passive.mark_ready_at(kind, receipt + Duration::from_secs(86_400)));
        assert!(!passive.is_ready_at(kind, receipt + Duration::from_secs(86_400)));
        assert!(!passive.take_ready_activation(kind));
    }
    assert!(
        DeliverySchedule::advised(
            receipt,
            Some(Duration::MAX - Duration::from_nanos(1)),
            policy(0, 0, 0),
        )
        .is_err()
    );
}
