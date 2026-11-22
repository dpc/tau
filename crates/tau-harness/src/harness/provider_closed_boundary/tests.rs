//! Precedence at a provider-closed boundary, independent of publication timing.

use super::*;

/// Cross both entry points with exact inference debt, accepted UI demand and
/// every phase of the protected automatic predecessor. Every winning action
/// must carry the original correlation, never a new id or the current head.
#[test]
fn rechecks_and_inference_share_one_precedence_table() {
    let key = ManualCompactionRequestKey::new(
        tau_proto::AgentId::parse("target").expect("agent id"),
        tau_proto::CompactionRequestId::parse("cr-test").expect("request id"),
    );
    let decision = tau_proto::AutomaticCompactionDecision {
        transaction_id: tau_proto::CompactionTransactionId::parse("ct-test")
            .expect("transaction id"),
        outer_turn_id: tau_proto::AgentOuterTurnId::parse("ot-test").expect("outer turn id"),
        model: "test/model".into(),
        threshold: tau_proto::TokenCount::new(10),
        evidence: None,
    };
    for intent in [BoundaryIntent::RecheckManual, BoundaryIntent::Dispatch] {
        for owner in [None, Some(tau_proto::AgentHead::Root)] {
            for manual in [None, Some(key.clone())] {
                for finish in [None, Some(false), Some(true)] {
                    let automatic =
                        finish.map(|ready| (decision.clone(), tau_proto::AgentHead::Root, ready));
                    let choice = BoundaryChoice::choose(intent, owner, automatic, manual.clone());
                    match choice {
                        BoundaryChoice::Manual(actual, debt) => {
                            assert!(finish.is_none());
                            assert_eq!(Some(actual), manual);
                            assert_eq!(owner, debt);
                        }
                        BoundaryChoice::Ordinary(debt) => {
                            assert!(
                                matches!(intent, BoundaryIntent::Dispatch)
                                    && manual.is_none()
                                    && finish.is_none()
                            );
                            assert_eq!(owner, debt);
                        }
                        BoundaryChoice::NoWork => assert!(
                            matches!(intent, BoundaryIntent::RecheckManual)
                                && manual.is_none()
                                && finish.is_none()
                        ),
                        BoundaryChoice::WaitForAutomatic => assert!(
                            finish == Some(false)
                                || (finish == Some(true)
                                    && matches!(intent, BoundaryIntent::RecheckManual))
                        ),
                        BoundaryChoice::StartAutomatic(actual, cut) => {
                            assert!(matches!(intent, BoundaryIntent::Dispatch));
                            assert_eq!(finish, Some(true));
                            assert_eq!(actual, decision);
                            assert_eq!(cut, tau_proto::AgentHead::Root);
                        }
                    }
                }
            }
        }
    }
}
