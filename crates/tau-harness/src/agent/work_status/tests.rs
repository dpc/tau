use super::*;

fn report(status: &mut WorkStatus, phase: AgentWorkStatusPhase, title: &str) -> bool {
    status.report_at(
        WorkStatusReport::new(phase, title.to_owned()).expect("valid report"),
        Instant::now(),
        false,
    )
}

/// Runtime mutation rejects protocol-only phases and noncanonical titles in
/// release-effective validation.
#[test]
fn report_validation_rejects_non_model_phases_and_titles() {
    for phase in [
        AgentWorkStatusPhase::Unreported,
        AgentWorkStatusPhase::Unknown,
    ] {
        assert!(WorkStatusReport::new(phase, "invalid".to_owned()).is_err());
    }
    for title in [
        "",
        "two\nlines",
        "line\u{2028}separator",
        "\u{2063}\u{2063}",
        "\u{2063}\u{1}",
        "bare SOH\u{1}",
        "not adjacent\u{2063} \u{1}",
        "interior LF\n\u{2063}",
        "interior line separator\u{2028}\u{2063}",
        "interior SOH\u{2063}\u{1}more text",
        "two SOHs\u{2063}\u{1}\u{1}",
    ] {
        assert!(
            WorkStatusReport::new(AgentWorkStatusPhase::Working, title.to_owned()).is_err(),
            "{title:?}"
        );
    }
}

#[test]
fn report_recovers_invisible_suffix_without_changing_interior_text() {
    let visible = "検証 🧑‍🔬 f(x\u{2063}y)";
    for suffix in [
        "",
        "\u{2063}\u{2063}",
        "\u{2063}\u{1}",
        "\u{2063} \u{2063}\u{1}",
    ] {
        let report = WorkStatusReport::new(
            AgentWorkStatusPhase::Waiting,
            format!(" {visible}{suffix}\t"),
        )
        .expect("valid status title");
        assert_eq!(report.title(), visible);
        assert_eq!(report.snapshot().title(), Some(visible));
    }
}

/// Parallel admissions count once; a settled non-working run gets one advisory.
#[test]
fn substantive_nonworking_rounds_request_one_reminder() {
    let mut status = WorkStatus::default();
    assert!(!status.take_working_reminder());
    for round in 1..=4 {
        for _ in 0..5 {
            status.record_substantive_tool_admission();
        }
        assert_eq!(status.take_working_reminder(), round == 3);
        assert!(!status.take_working_reminder());
    }
}

/// An accepted Working report suppresses the current round's reminder in either
/// parallel order, including an unchanged accepted report.
#[test]
fn parallel_working_report_suppresses_reminder_in_either_order() {
    let mut status = WorkStatus::default();
    assert!(report(
        &mut status,
        AgentWorkStatusPhase::Working,
        "parallel status first"
    ));
    status.record_substantive_tool_admission();
    assert!(!status.take_working_reminder());

    assert!(report(
        &mut status,
        AgentWorkStatusPhase::Done,
        "between rounds"
    ));
    status.record_substantive_tool_admission();
    assert!(report(
        &mut status,
        AgentWorkStatusPhase::Working,
        "parallel status last"
    ));
    assert!(!status.take_working_reminder());

    status.record_substantive_tool_admission();
    assert!(!report(
        &mut status,
        AgentWorkStatusPhase::Working,
        "parallel status last"
    ));
    assert!(!status.take_working_reminder());
}

/// Working persists across later inputs without per-activation acknowledgement;
/// Done and Blocked require a fresh Working transition before later tool work.
#[test]
fn current_phase_alone_controls_later_tool_reminders() {
    let mut status = WorkStatus::default();
    assert!(report(
        &mut status,
        AgentWorkStatusPhase::Working,
        "persistent work"
    ));
    for _ in 0..3 {
        status.record_substantive_tool_admission();
        assert!(!status.take_working_reminder());
    }
    for phase in [AgentWorkStatusPhase::Done, AgentWorkStatusPhase::Blocked] {
        status.reset_working_reminder_rounds();
        assert!(report(&mut status, phase, "not currently working"));
        for round in 1..=3 {
            status.record_substantive_tool_admission();
            assert_eq!(status.take_working_reminder(), round == 3);
        }
    }
}

/// Rejected status input cannot clear a reminder obligation created by
/// substantive nonworking work.
#[test]
fn rejected_status_report_does_not_suppress_working_reminder() {
    let mut status = WorkStatus::default();
    for _ in 0..2 {
        status.record_substantive_tool_admission();
        assert!(!status.take_working_reminder());
    }
    status.record_substantive_tool_admission();
    assert!(WorkStatusReport::new(AgentWorkStatusPhase::Unreported, "invalid".to_owned()).is_err());
    assert!(status.take_working_reminder());
}

/// Working receives two successful-final challenges before the escape accepts
/// the third; unsuccessful terminals still take the invalidating accept path.
#[test]
fn working_final_gate_has_bounded_escape() {
    let mut status = WorkStatus::default();
    assert!(report(
        &mut status,
        AgentWorkStatusPhase::Working,
        "must finish explicitly"
    ));
    for _ in 0..2 {
        // Correctly repeating the same Working report rearms the reminder,
        // but does not grant unlimited final retries in this Working epoch.
        assert!(!report(
            &mut status,
            AgentWorkStatusPhase::Working,
            "must finish explicitly"
        ));
        assert_eq!(
            status.decide_final(true),
            Some(FinalStatusDecision::Challenge)
        );
        status.record_final_challenge();
        status.record_reminder_delivery();
    }
    assert_eq!(status.decide_final(true), Some(FinalStatusDecision::Accept));
    assert_eq!(
        status.decide_final(false),
        Some(FinalStatusDecision::Accept)
    );
    assert!(status.invalidate_working());
    assert_eq!(status.decide_final(true), None);
}

/// Done, Blocked, and Waiting disable final-status gating without changing the
/// runtime into an implicit Working epoch.
#[test]
fn terminal_reports_disable_final_status_gate() {
    for phase in [
        AgentWorkStatusPhase::Done,
        AgentWorkStatusPhase::Blocked,
        AgentWorkStatusPhase::Waiting,
    ] {
        let mut status = WorkStatus::default();
        assert!(report(&mut status, phase, "terminal report"));
        assert_eq!(status.phase(), phase);
        assert_eq!(status.decide_final(true), None);
        assert_eq!(status.epoch(), tau_proto::AgentWorkStatusEpoch::initial());
    }
}

/// Three consecutive input-wait timeouts produce one advisory, while reported
/// Waiting and substantive progress suppress or reset the no-progress run.
#[test]
fn repeated_wait_guard_is_one_shot_and_progress_scoped() {
    let mut status = WorkStatus::default();
    assert!(!status.record_input_wait_timeout());
    assert!(!status.record_input_wait_timeout());
    assert!(status.record_input_wait_timeout());
    assert!(!status.record_input_wait_timeout());

    status.record_substantive_tool_progress();
    assert!(!status.record_input_wait_timeout());
    assert!(!status.record_input_wait_timeout());
    assert!(status.record_input_wait_timeout());

    assert!(report(
        &mut status,
        AgentWorkStatusPhase::Waiting,
        "awaiting review"
    ));
    for _ in 0..4 {
        assert!(!status.record_input_wait_timeout());
    }
}

/// Wait accounting uses the union of overlapping installed waits, pauses after
/// settlement, and resumes without resetting the current Working epoch.
#[test]
fn wait_accounting_accumulates_union_within_working_epoch() {
    let start = Instant::now();
    let mut status = WorkStatus::default();
    assert!(
        status.report_at(
            WorkStatusReport::new(AgentWorkStatusPhase::Working, "waiting".to_owned())
                .expect("valid report"),
            start,
            false,
        )
    );

    status.synchronize_wait_at(true, start + Duration::from_secs(5 * 60));
    status.synchronize_wait_at(true, start + Duration::from_secs(10 * 60));
    status.synchronize_wait_at(false, start + Duration::from_secs(15 * 60));
    assert_eq!(status.next_wait_deadline(), None);

    status.synchronize_wait_at(true, start + Duration::from_secs(20 * 60));
    assert_eq!(
        status.next_wait_deadline(),
        Some(start + Duration::from_secs(25 * 60))
    );
    assert_eq!(
        status.take_crossed_wait_threshold_at(start + Duration::from_secs(25 * 60)),
        Some(15)
    );
}

/// A new Working epoch resets accumulated duration and the crossed-threshold
/// cursor even when another wait remains installed.
#[test]
fn new_working_epoch_resets_wait_accounting() {
    let start = Instant::now();
    let mut status = WorkStatus::default();
    assert!(
        status.report_at(
            WorkStatusReport::new(AgentWorkStatusPhase::Working, "first".to_owned())
                .expect("valid report"),
            start,
            true,
        )
    );
    assert_eq!(
        status.take_crossed_wait_threshold_at(start + Duration::from_secs(15 * 60)),
        Some(15)
    );
    assert!(status.report_at(
        WorkStatusReport::new(AgentWorkStatusPhase::Done, "done".to_owned()).expect("valid report"),
        start + Duration::from_secs(16 * 60),
        true,
    ));
    assert!(
        status.report_at(
            WorkStatusReport::new(AgentWorkStatusPhase::Working, "second".to_owned())
                .expect("valid report"),
            start + Duration::from_secs(20 * 60),
            true,
        )
    );
    assert_eq!(
        status.next_wait_deadline(),
        Some(start + Duration::from_secs(35 * 60))
    );
}

/// An exclusive cut is a bound on crossing time, not accumulated wait time.
#[test]
fn settled_wait_at_or_before_exclusive_cut_keeps_exact_crossings() {
    let mut status = WorkStatus::default();
    assert!(report(
        &mut status,
        AgentWorkStatusPhase::Working,
        "waiting"
    ));
    let start = Instant::now();
    let cut = start + Duration::from_secs(30 * 60);
    status.synchronize_wait_at(true, start);
    let mut earlier = status.clone();
    earlier.synchronize_wait_at(false, start + Duration::from_secs(15 * 60));
    let mut due = earlier
        .take_all_crossed_wait_thresholds_at(WorkWaitCut::Before(cut))
        .expect("earlier crossing");
    assert_eq!(due.pop_next(), Some(15));
    assert!(due.is_empty());
    assert_eq!(earlier.next_wait_deadline(), None);

    status.synchronize_wait_at(false, cut);
    let mut due = status
        .take_all_crossed_wait_thresholds_at(WorkWaitCut::Before(cut))
        .expect("partial catch-up");
    assert_eq!(due.pop_next(), Some(15));
    assert!(due.is_empty());
    assert_eq!(status.next_wait_deadline(), Some(cut));
    let mut due = status
        .take_all_crossed_wait_thresholds_at(WorkWaitCut::Through(cut))
        .expect("deferred crossing");
    assert_eq!(due.pop_next(), Some(30));
    assert!(due.is_empty());
    assert_eq!(status.next_wait_deadline(), None);
}
