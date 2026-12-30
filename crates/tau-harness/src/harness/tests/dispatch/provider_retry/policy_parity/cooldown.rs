//! Profile replacement and canonical outcome boundaries for shared cooldowns.
use tau_proto::ProviderRetryCategory::Throttle;

use super::*;

pub(super) fn rotate_profile(f: &mut PolicyHarness) {
    f.epoch += 1;
    f.h.handle_extension_event_inner(
        &f.source,
        Event::ProviderProfileEpochReported(tau_proto::ProviderProfileEpochReport {
            provider: tau_proto::ProviderName::new("test"),
            profile_epoch: f.epoch,
        }),
    )
    .expect("rotate");
}

#[test]
fn replaced_profile_hint_never_becomes_independent_backoff() {
    for rotate_first in [false, true] {
        let temp = TempDir::new().expect("temp");
        let mut f = PolicyHarness::new(temp.path());
        let owner = f.ordinary();
        let first = f.request(&owner);
        f.admit(&first);
        if rotate_first {
            rotate_profile(&mut f);
        }
        f.fail(&first, Throttle, Some(600_000));
        if !rotate_first {
            assert!(f.cooling());
            rotate_profile(&mut f);
        }
        assert!(!f.cooling());
        let retry = &f.h.prompt_coordination.provider_admission.retries[&owner]
            .failed
            .retry;
        assert!(retry.delay_millis <= 60_000);
        let successor = retry.successor_agent_prompt_id.clone();
        assert!(f.deadline(&owner) <= Instant::now() + Duration::from_secs(60));
        make_retry_due(&mut f.h, &owner);
        assert_eq!(f.request(&owner).agent_prompt_id, successor);
        f.h.shutdown().expect("shutdown");
    }
}

#[test]
fn stale_throttle_cannot_extend_or_supersede_current_evidence() {
    let temp = TempDir::new().expect("temp");
    let mut f = PolicyHarness::new(temp.path());
    let old = f.ordinary();
    let stale = f.request(&old);
    f.admit(&stale);
    rotate_profile(&mut f);
    let owner = f.ordinary();
    let first = f.request(&owner);
    f.admit(&first);
    let cooldown_started = Instant::now();
    f.fail(&first, Throttle, Some(60_000));
    let cooldown_installed = Instant::now();
    assert!(f.h.retry_provider_attempt_now(&owner, Some(&first.agent_prompt_id)));
    let probe = f.request(&owner);
    f.admit(&probe);
    let peer = f.ordinary();
    f.admit(&f.request(&peer));
    let deadline = f.deadline(&peer);
    f.fail(&stale, Throttle, Some(600_000));
    assert!(f.cooling());
    assert_eq!(f.deadline(&peer), deadline);
    assert!(
        f.h.prompt_coordination.provider_admission.retries[&old]
            .failed
            .retry
            .delay_millis
            <= 60_000
    );
    // The first peer's deadline was already parked. A new peer must read the
    // live cooldown before the probe succeeds and clears that evidence.
    let fresh_peer = f.ordinary();
    f.admit(&f.request(&fresh_peer));
    assert!(f.executions(&fresh_peer).is_empty());
    assert!(
        (cooldown_started + Duration::from_secs(60)..=cooldown_installed + Duration::from_secs(65))
            .contains(&f.deadline(&fresh_peer)),
        "fresh admission must use the original cooldown plus bounded jitter"
    );
    f.succeed(&owner);
    assert!(!f.cooling());
    assert!(f.deadline(&peer) < deadline);
    f.h.shutdown().expect("shutdown");
}

#[test]
fn legacy_throttle_keeps_independent_hint() {
    let temp = TempDir::new().expect("temp");
    let mut f = PolicyHarness::new(temp.path());
    f.h.extensions
        .entries
        .get_mut(&f.source)
        .expect("provider")
        .peer_capabilities
        .remove(&tau_proto::PeerCapability::ProviderAttemptAdmission);
    let owner = f.ordinary();
    let prompt = read_nth_prompt_created(&f.h, 0);
    f.fail_prompt(
        &prompt.agent_prompt_id,
        &prompt.agent_id,
        Throttle,
        Some(600_000),
    );
    assert!(!f.cooling());
    assert!(
        f.h.prompt_coordination.provider_admission.retries[&owner]
            .failed
            .retry
            .delay_millis
            >= 600_000
    );
    f.h.shutdown().expect("shutdown");
}

#[test]
fn standalone_manual_probe_requires_a_valid_window_to_release_peers() {
    for valid in [false, true] {
        let temp = TempDir::new().expect("temp");
        let mut f = PolicyHarness::new(temp.path());
        let compact = f.compact();
        let first = f.request(&compact);
        f.admit(&first);
        f.fail(&first, Throttle, Some(600_000));
        assert!(f.h.retry_provider_attempt_now(&compact, Some(&first.agent_prompt_id)));
        let probe = f.request(&compact);
        assert_eq!(probe.attempt.get(), 2);
        assert!(matches!(
            probe.mode,
            tau_proto::ProviderAttemptPreparationMode::Manual { .. }
        ));
        f.admit(&probe);
        let peer = f.ordinary();
        f.admit(&f.request(&peer));
        let deadline = f.deadline(&peer);
        let prompt = f.executions(&compact).pop().expect("probe");
        assert_eq!(prompt.agent_prompt_id, probe.agent_prompt_id);
        let mut response = standalone_compaction_success_response(&prompt, "summary");
        if !valid {
            response.output_items.clear();
        }
        f.h.handle_extension_event_inner(
            &f.source,
            Event::ProviderResponseFinishedReported(response.into()),
        )
        .expect("end turn");
        if valid {
            assert_eq!(
                event_log_count(&f.h, |e| matches!(e, Event::AgentCompacted(_))),
                1
            );
            assert!(!f.cooling());
            assert!(f.deadline(&peer) < deadline);
        } else {
            assert_eq!(
                event_log_count(&f.h, |e| matches!(
                    e,
                    Event::AgentStandaloneCompactionFailed(failed)
                        if failed.reason == tau_proto::StandaloneCompactionFailureReason::InvalidWindow
                )),
                1
            );
            assert!(f.cooling());
            assert_eq!(f.deadline(&peer), deadline);
            assert!(f.executions(&peer).is_empty());
        }
        f.h.shutdown().expect("shutdown");
    }
}
