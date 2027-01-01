mod incremental_compaction;
use std::sync::{Arc, atomic as path_std_sync_atomic, mpsc as path_std_sync_mpsc};
use std::{io as path_std_io, net as path_std_net, sync as path_std_sync, time as path_std_time};

use tungstenite::protocol::frame::coding::CloseCode;

use super::*;
use crate::cache_diagnostic::tests as cache_capture_tests;

/// In-memory trace writer for runtime-level production assertions.
#[derive(Clone, Default)]
struct TraceWriter(path_std_sync::Arc<path_std_sync::Mutex<Vec<u8>>>);

impl path_std_io::Write for TraceWriter {
    /// Append formatted trace bytes.
    fn write(&mut self, bytes: &[u8]) -> path_std_io::Result<usize> {
        self.0.lock().expect("trace lock").extend_from_slice(bytes);
        Ok(bytes.len())
    }

    /// The in-memory sink has no external buffer.
    fn flush(&mut self) -> path_std_io::Result<()> {
        Ok(())
    }
}

/// Retry identity retains only an account digest: bearer rotation is invisible,
/// raw account content is absent, and missing identity stays fail-closed.
#[test]
fn chatgpt_retry_identity_is_closed_and_credential_free() {
    let provider = ProviderName::new("chatgpt");
    let model = ModelName::new("gpt-5.6-sol");
    let resolved = |bearer: &str, account_id: Option<&str>| {
        resolved_config_for_provider_model(
            &provider,
            &model,
            ResolvedCredentials::new(bearer.to_owned(), account_id.map(str::to_owned)),
            CodexMode::Standard,
        )
    };
    let account_canary = "private-account-canary";
    let identity =
        resolved("private-bearer-canary-a", Some(account_canary)).chatgpt_retry_identity();
    let rotated =
        resolved("private-bearer-canary-b", Some(account_canary)).chatgpt_retry_identity();
    assert!(
        identity == rotated,
        "bearer rotation preserves retry account"
    );
    assert!(
        !identity
            .account_digest
            .expect("non-empty account produces digest")
            .as_bytes()
            .windows(account_canary.len())
            .any(|window| window == account_canary.as_bytes()),
        "closed proof must not retain raw account content"
    );
    for missing_account in [None, Some(""), Some(" \t")] {
        let missing = resolved("private-bearer-canary-c", missing_account).chatgpt_retry_identity();
        assert!(missing.account_digest.is_none());
        assert!(
            !resolved("new-bearer", Some(account_canary)).matches_chatgpt_retry_identity(&missing)
        );
    }
}

/// Test cancellation source that reports when admission has entered its
/// mutex-protected pre-state check.
struct AdmissionEntered(path_std_sync_mpsc::Sender<()>);

impl TurnAbort for AdmissionEntered {
    fn is_aborted(&mut self) -> bool {
        self.0.send(()).expect("admission observer");
        false
    }

    fn register_waker(
        &mut self,
        _waker: Arc<dyn Fn() + Send + Sync + 'static>,
    ) -> Box<dyn TurnAbortWaker> {
        Box::new(NeverAbortWaker)
    }
}

/// A fresh runtime must not create capability evidence or contact the provider
/// until compaction explicitly asks for admission.
#[test]
fn compact_admission_does_not_probe_proactively() {
    let runtime = CodexRuntime::new(Arc::new(crate::test_network_policy()));

    assert!(
        runtime
            .compact_routes
            .states
            .lock()
            .expect("compact admission lock")
            .is_empty()
    );
}

/// Negative evidence remains authoritative for an unchanged credential/account
/// identity and admits no new probe.
#[test]
fn compact_admission_retains_unchanged_identity_rejection() {
    let runtime = CodexRuntime::new(Arc::new(crate::test_network_policy()));
    let identity = InferenceProfileIdentity(11);
    assert!(runtime.mark_compact_route_unavailable(identity));

    assert!(matches!(
        runtime.acquire_compact_probe(identity, &mut NeverAbort),
        CompactAdmissionResult::Unavailable
    ));
}

/// Rotating credential/account identity invalidates only the stale generation:
/// the old identity stays negative while the new identity owns one fresh probe.
#[test]
fn compact_admission_changed_identity_gets_one_fresh_probe() {
    let runtime = CodexRuntime::new(Arc::new(crate::test_network_policy()));
    let stale = InferenceProfileIdentity(21);
    let fresh = InferenceProfileIdentity(22);
    assert!(runtime.mark_compact_route_unavailable(stale));

    let CompactAdmissionResult::Probe(probe) =
        runtime.acquire_compact_probe(fresh, &mut NeverAbort)
    else {
        panic!("fresh identity must own one probe");
    };
    assert!(matches!(
        runtime.acquire_compact_probe(stale, &mut NeverAbort),
        CompactAdmissionResult::Unavailable
    ));
    probe.complete(CompactRouteState::Available);
}

/// Retiring a superseded credential generation removes only its negative
/// capability observation, bounding live runtime state without disturbing
/// another generation's admission result.
#[test]
fn compact_admission_retires_superseded_negative_identity() {
    let runtime = CodexRuntime::new(Arc::new(crate::test_network_policy()));
    let stale = InferenceProfileIdentity(23);
    let current = InferenceProfileIdentity(24);
    assert!(runtime.mark_compact_route_unavailable(stale));
    assert!(runtime.mark_compact_route_unavailable(current));

    runtime.retire_compact_identity(stale);

    assert!(matches!(
        runtime.acquire_compact_probe(stale, &mut NeverAbort),
        CompactAdmissionResult::Probe(_)
    ));
    assert!(matches!(
        runtime.acquire_compact_probe(current, &mut NeverAbort),
        CompactAdmissionResult::Unavailable
    ));
}

/// A waiter bound to a retired probe cannot adopt a replacement generation
/// that installs and completes before the waiter reacquires the admission lock.
#[test]
fn compact_admission_waiter_rejects_replacement_probe_generation() {
    let runtime = Arc::new(CodexRuntime::new(Arc::new(crate::test_network_policy())));
    let identity = InferenceProfileIdentity(26);
    let CompactAdmissionResult::Probe(stale_probe) =
        runtime.acquire_compact_probe(identity, &mut NeverAbort)
    else {
        panic!("first probe");
    };
    let waiter_runtime = Arc::clone(&runtime);
    let (entered_tx, entered_rx) = path_std_sync_mpsc::channel();
    let waiter = std::thread::spawn(move || {
        matches!(
            waiter_runtime.acquire_compact_probe(identity, &mut AdmissionEntered(entered_tx)),
            CompactAdmissionResult::Unavailable
        )
    });
    entered_rx.recv().expect("waiter entered compact admission");

    let replacement_generation = stale_probe.generation.saturating_add(1);
    {
        let mut routes = runtime
            .compact_routes
            .states
            .lock()
            .expect("compact admission lock");
        assert_eq!(
            routes.remove(&identity),
            Some(CompactRouteObservation {
                generation: stale_probe.generation,
                state: CompactRouteState::Probing,
            })
        );
        routes.insert(
            identity,
            CompactRouteObservation {
                generation: replacement_generation,
                state: CompactRouteState::Available,
            },
        );
        runtime.compact_routes.changed.notify_all();
    }

    assert!(
        waiter.join().expect("retired probe waiter"),
        "a waiter for retired work must not adopt a replacement result"
    );
    assert!(!stale_probe.complete(CompactRouteState::Unavailable));
    assert!(matches!(
        runtime.acquire_compact_probe(identity, &mut NeverAbort),
        CompactAdmissionResult::Admitted
    ));
}

/// A late unavailable result created before main-loop retirement cannot remain
/// after the stale worker message observes that the identity is superseded.
#[test]
fn compact_admission_cleans_late_negative_after_retirement() {
    let runtime = CodexRuntime::new(Arc::new(crate::test_network_policy()));
    let identity = InferenceProfileIdentity(27);
    assert!(runtime.mark_compact_route_unavailable(identity));
    runtime.retire_compact_identity(identity);

    assert!(
        runtime.mark_compact_route_unavailable(identity),
        "simulate a late worker result installed before main-loop arbitration"
    );
    runtime.retire_compact_identity(identity);

    assert!(matches!(
        runtime.acquire_compact_probe(identity, &mut NeverAbort),
        CompactAdmissionResult::Probe(_)
    ));
}

/// Negative capability observations are runtime-only: a cold runtime after
/// restart admits one fresh probe instead of restoring a prior generation.
#[test]
fn compact_admission_restart_drops_negative_identity() {
    let identity = InferenceProfileIdentity(25);
    let runtime = CodexRuntime::new(Arc::new(crate::test_network_policy()));
    assert!(runtime.mark_compact_route_unavailable(identity));
    drop(runtime);

    let restarted = CodexRuntime::new(Arc::new(crate::test_network_policy()));
    assert!(matches!(
        restarted.acquire_compact_probe(identity, &mut NeverAbort),
        CompactAdmissionResult::Probe(_)
    ));
}

/// Concurrent requests for one fresh identity wait behind the first probe and
/// all become admitted after its successful capability result.
#[test]
fn compact_admission_coalesces_successful_concurrent_requests() {
    let runtime = Arc::new(CodexRuntime::new(Arc::new(crate::test_network_policy())));
    let identity = InferenceProfileIdentity(31);
    let CompactAdmissionResult::Probe(probe) =
        runtime.acquire_compact_probe(identity, &mut NeverAbort)
    else {
        panic!("first request must own the probe");
    };
    let waiter_runtime = Arc::clone(&runtime);
    let (entered_tx, entered_rx) = path_std_sync_mpsc::channel();
    let waiter = std::thread::spawn(move || {
        matches!(
            waiter_runtime.acquire_compact_probe(identity, &mut AdmissionEntered(entered_tx)),
            CompactAdmissionResult::Admitted
        )
    });

    entered_rx.recv().expect("waiter entered compact admission");
    probe.complete(CompactRouteState::Available);

    assert!(waiter.join().expect("compact waiter"));
    assert!(matches!(
        runtime.acquire_compact_probe(identity, &mut NeverAbort),
        CompactAdmissionResult::Admitted
    ));
}

/// A compaction-specific rejection publishes one negative result to every
/// waiter, so no waiter can start a redundant probe for that generation.
#[test]
fn compact_admission_coalesces_rejection_for_all_waiters() {
    let runtime = Arc::new(CodexRuntime::new(Arc::new(crate::test_network_policy())));
    let identity = InferenceProfileIdentity(41);
    let CompactAdmissionResult::Probe(probe) =
        runtime.acquire_compact_probe(identity, &mut NeverAbort)
    else {
        panic!("first request must own the probe");
    };
    let waiter_runtime = Arc::clone(&runtime);
    let (entered_tx, entered_rx) = path_std_sync_mpsc::channel();
    let waiter = std::thread::spawn(move || {
        matches!(
            waiter_runtime.acquire_compact_probe(identity, &mut AdmissionEntered(entered_tx)),
            CompactAdmissionResult::Unavailable
        )
    });

    entered_rx.recv().expect("waiter entered compact admission");
    probe.complete(CompactRouteState::Unavailable);

    assert!(waiter.join().expect("compact waiter"));
    assert!(matches!(
        runtime.acquire_compact_probe(identity, &mut NeverAbort),
        CompactAdmissionResult::Unavailable
    ));
}

/// Cancellation of the actual first compact call must not turn a live,
/// independent waiter's native request into an unsupported local fallback.
#[test]
fn compact_canceled_probe_owner_preserves_native_waiter() {
    /// Pause the owner after admission, then cancel it before dispatch.
    struct CancelAfterAdmission {
        /// Whether admission has already checked cancellation.
        admitted: bool,
        /// Signals that the probe is owned outside the admission lock.
        owned: path_std_sync_mpsc::Sender<()>,
        /// Releases cancellation only after the independent waiter is waiting.
        cancel: path_std_sync_mpsc::Receiver<()>,
    }
    impl TurnAbort for CancelAfterAdmission {
        fn is_aborted(&mut self) -> bool {
            if !self.admitted {
                self.admitted = true;
                return false;
            }
            self.owned.send(()).expect("report probe ownership");
            self.cancel
                .recv_timeout(Duration::from_secs(5))
                .expect("release owner cancellation");
            true
        }

        fn register_waker(
            &mut self,
            _waker: Arc<dyn Fn() + Send + Sync + 'static>,
        ) -> Box<dyn TurnAbortWaker> {
            Box::new(NeverAbortWaker)
        }
    }

    let server = spawn_loopback_server(LoopbackResponseMode::CompactExactSuccess);
    let config = ResolvedConfig {
        native_compaction: true,
        inner: native_compact_test_config(server.base_url()),
    };
    let runtime = CodexRuntime::new(Arc::new(crate::test_network_policy()));
    let session_id = tau_proto::SessionId::parse("session-probe-cancel").expect("session");
    let agent_id = tau_proto::AgentId::parse("agent-probe-cancel").expect("agent");
    let context = compact_trigger_context();
    let request = test_prompt_payload(&session_id, &agent_id, &context);
    let (owned_tx, owned_rx) = path_std_sync_mpsc::channel();
    let (cancel_tx, cancel_rx) = path_std_sync_mpsc::channel();
    let (entered_tx, entered_rx) = path_std_sync_mpsc::channel();
    std::thread::scope(|scope| {
        let owner = scope.spawn(|| {
            runtime.compact(
                "ap-canceled-probe-owner",
                &config,
                &request,
                &mut CancelAfterAdmission {
                    admitted: false,
                    owned: owned_tx,
                    cancel: cancel_rx,
                },
            )
        });
        owned_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("owner acquired probe");
        let waiter = scope.spawn(|| {
            runtime.compact(
                "ap-independent-probe-waiter",
                &config,
                &request,
                &mut AdmissionEntered(entered_tx),
            )
        });
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("waiter entered locked admission");
        cancel_tx.send(()).expect("cancel owner");
        assert!(matches!(
            owner.join().expect("owner"),
            CompactOutcome::Canceled {
                backend_reached: false
            }
        ));
        assert!(matches!(
            waiter.join().expect("waiter"),
            CompactOutcome::Finished { .. }
        ));
    });
    assert_eq!(
        server.counts().ws_upgrade_requests.load(Ordering::SeqCst),
        1,
        "only the independent waiter dispatches native work"
    );
    assert_eq!(server.counts().http_post_requests.load(Ordering::SeqCst), 0);
}

/// A canceled waiter must not reclaim abandoned work, and repeated abandonment
/// must retain admission identity until explicit retirement revokes it.
#[test]
fn compact_admission_canceled_waiter_does_not_reclaim_abandoned_probe() {
    /// Reports entry and cancels on the next admission check.
    struct CancelOnWake(Option<path_std_sync_mpsc::Sender<()>>);
    impl TurnAbort for CancelOnWake {
        fn is_aborted(&mut self) -> bool {
            if let Some(entered) = self.0.take() {
                entered.send(()).expect("entered");
                false
            } else {
                true
            }
        }

        fn register_waker(
            &mut self,
            _waker: Arc<dyn Fn() + Send + Sync + 'static>,
        ) -> Box<dyn TurnAbortWaker> {
            Box::new(NeverAbortWaker)
        }
    }
    let runtime = Arc::new(CodexRuntime::new(Arc::new(crate::test_network_policy())));
    let identity = InferenceProfileIdentity(42);
    let CompactAdmissionResult::Probe(owner) =
        runtime.acquire_compact_probe(identity, &mut NeverAbort)
    else {
        panic!("initial owner");
    };
    let generation = owner.generation;
    let waiter_runtime = Arc::clone(&runtime);
    let (entered_tx, entered_rx) = path_std_sync_mpsc::channel();
    let waiter = std::thread::spawn(move || {
        matches!(
            waiter_runtime.acquire_compact_probe(identity, &mut CancelOnWake(Some(entered_tx))),
            CompactAdmissionResult::Canceled
        )
    });
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("waiter");
    drop(owner);
    assert!(waiter.join().expect("canceled waiter"));
    for _ in 0..2 {
        let CompactAdmissionResult::Probe(replacement) =
            runtime.acquire_compact_probe(identity, &mut NeverAbort)
        else {
            panic!("abandoned probe must remain claimable");
        };
        assert_eq!(replacement.generation, generation);
        drop(replacement);
    }
    runtime.retire_compact_identity(identity);
    let CompactAdmissionResult::Probe(replacement) =
        runtime.acquire_compact_probe(identity, &mut NeverAbort)
    else {
        panic!("retired identity starts a new admission lifetime");
    };
    assert_ne!(replacement.generation, generation);
}

/// Multiple surviving waiters must elect only one new probe owner after
/// abandonment, even if that owner finishes before another waiter wakes.
#[test]
fn compact_admission_abandoned_probe_is_reclaimed_once() {
    let runtime = Arc::new(CodexRuntime::new(Arc::new(crate::test_network_policy())));
    let identity = InferenceProfileIdentity(43);
    let CompactAdmissionResult::Probe(owner) =
        runtime.acquire_compact_probe(identity, &mut NeverAbort)
    else {
        panic!("initial owner");
    };
    let (waiters, entered): (Vec<_>, Vec<_>) = (0..2)
        .map(|_| {
            let runtime = Arc::clone(&runtime);
            let (entered_tx, entered_rx) = path_std_sync_mpsc::channel();
            let waiter = std::thread::spawn(move || {
                match runtime.acquire_compact_probe(identity, &mut AdmissionEntered(entered_tx)) {
                    CompactAdmissionResult::Probe(probe) => {
                        assert!(probe.complete(CompactRouteState::Available));
                        true
                    }
                    CompactAdmissionResult::Admitted => false,
                    _ => panic!("abandonment is not native absence or cancellation"),
                }
            });
            (waiter, entered_rx)
        })
        .unzip();
    for receiver in &entered {
        receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("waiter entered");
    }
    drop(owner);
    let probe_count = waiters
        .into_iter()
        .map(|waiter| usize::from(waiter.join().expect("surviving waiter")))
        .sum::<usize>();
    assert_eq!(probe_count, 1);
}

/// Ensures the enabled real Codex response producer submits typed response
/// metadata through the shared compressed-capture boundary.
#[test]
fn debug_response_producer_submits_typed_compressed_capture_job() {
    let response = tau_proto::ProviderResponseFinishedReport {
        dispatch_to_first_semantic_us: None,
        compaction_input_bytes: None,
        error_category: None,
        automatic_compaction_decision: None,
        estimated_api_cost_rates: None,
        estimated_api_cost_increment: None,
        agent_prompt_id: tau_proto::AgentPromptId::parse("prompt-test").expect("prompt id"),
        agent_id: tau_proto::AgentId::parse("agent-test").expect("agent id"),
        stop_reason: tau_proto::ProviderStopReason::EndTurn,
        error: None,
        failure_kind: None,
        context_limit_telemetry: None,
        recovery_disposition: tau_proto::ContextRecoveryDisposition::None,
        output_length_disposition: tau_proto::OutputLengthDisposition::None,
        output_items: Vec::new(),
        originator: tau_proto::PromptOriginator::User,
        usage: None,
        compaction_original_input_tokens: None,
        compaction_output_tokens: None,
        backend: Some(tau_proto::ProviderBackend {
            kind: tau_proto::ProviderBackendKind::Responses,
            base_url: "https://example.invalid".to_owned(),
            transport: tau_proto::ProviderBackendTransport::Websocket,
            stale_chain_fallback: false,
        }),
        provider_attempt: Default::default(),
        provider_response_id: Some("response-test".to_owned()),
        ws_pool_delta: None,
    };
    let mut submitted = None;

    let session_id = tau_proto::SessionId::parse("session-test").expect("session id");
    submit_response_debug_with(&session_id, true, &response, None, |capture| {
        submitted = Some(capture);
    });

    let capture = submitted.expect("capture submitted");
    assert_eq!(capture.session_id().as_str(), "session-test");
    assert_eq!(capture.agent_prompt_id(), Some(&response.agent_prompt_id));
    assert_eq!(
        capture.class(),
        tau_provider::debug_capture_writer::ProviderDebugCaptureClass::WebsocketResponse
    );
    let metadata: serde_json::Value = serde_json::from_slice(capture.json()).expect("capture JSON");
    assert_eq!(metadata["provider_response_id"], "response-test");
    assert_eq!(
        metadata["provider_response_finished"]["agent_prompt_id"],
        "prompt-test"
    );
}

/// Current and explicitly configured historical ChatGPT models carry public
/// ordinary/output comparison prices but
/// leave private-route cache billing to the non-authoritative central fallback.
#[test]
fn chatgpt_models_publish_basic_non_cache_prices() {
    let models = models_for_provider(&ProviderName::new("chatgpt"));
    let sol = models
        .iter()
        .find(|model| model.id.model.as_str() == "gpt-5.6-sol")
        .expect("sol model");
    assert!(sol.est_cached_input_cost_1m_usd.is_none());
    assert!(sol.est_cache_write_input_cost_1m_usd.is_none());
    let sol = sol.estimated_api_cost_rates();
    let terra = models
        .iter()
        .find(|model| model.id.model.as_str() == "gpt-5.6-terra")
        .expect("terra model")
        .estimated_api_cost_rates();
    let luna = models
        .iter()
        .find(|model| model.id.model.as_str() == "gpt-5.6-luna")
        .expect("luna model")
        .estimated_api_cost_rates();
    let provider = ProviderName::new("chatgpt");
    let gpt_5_4 = model_info(&provider, "gpt-5.4", CodexMode::Standard).estimated_api_cost_rates();
    let mini =
        model_info(&provider, "gpt-5.4-mini", CodexMode::Standard).estimated_api_cost_rates();

    assert_eq!(sol.uncached_input.as_micro_usd(), 5_000_000);
    assert_eq!(
        sol.cached_input,
        tau_proto::ESTIMATED_API_COST_FALLBACK.cached_input
    );
    assert_eq!(sol.output.as_micro_usd(), 30_000_000);
    assert_eq!(terra.uncached_input.as_micro_usd(), 2_000_000);
    assert_eq!(
        terra.cached_input,
        tau_proto::ESTIMATED_API_COST_FALLBACK.cached_input
    );
    assert_eq!(terra.output.as_micro_usd(), 12_000_000);
    assert_eq!(luna.uncached_input.as_micro_usd(), 200_000);
    assert_eq!(
        luna.cached_input,
        tau_proto::ESTIMATED_API_COST_FALLBACK.cached_input
    );
    assert_eq!(luna.output.as_micro_usd(), 1_200_000);
    assert_eq!(gpt_5_4.uncached_input.as_micro_usd(), 2_500_000);
    assert_eq!(
        gpt_5_4.cached_input,
        tau_proto::ESTIMATED_API_COST_FALLBACK.cached_input
    );
    assert_eq!(gpt_5_4.output.as_micro_usd(), 15_000_000);
    assert_eq!(mini.uncached_input.as_micro_usd(), 750_000);
    assert_eq!(
        mini.cached_input,
        tau_proto::ESTIMATED_API_COST_FALLBACK.cached_input
    );
    assert_eq!(mini.output.as_micro_usd(), 4_500_000);
}

#[test]
fn gpt_5_6_sol_standard_api_price_basis() {
    let rates = estimated_api_prices("gpt-5.6-sol");
    assert_eq!(rates.uncached_input.as_micro_usd(), 5_000_000);
    assert_eq!(rates.cached_input.as_micro_usd(), 500_000);
    assert_eq!(
        rates.cache_write_input.map(|rate| rate.as_micro_usd()),
        Some(6_250_000)
    );
    assert_eq!(rates.output.as_micro_usd(), 30_000_000);
}

/// GPT-6 aliases publish all standard short-context equivalent API rates, and
/// those rates independently price ordinary input, cache reads, cache writes,
/// and output without representing long-context or service-tier prices.
#[test]
fn gpt_6_aliases_publish_all_standard_short_context_prices() {
    for provider in ["chatgpt", "work-chatgpt"] {
        let models = models_for_provider(&ProviderName::new(provider));
        for (model_id, expected) in [
            (
                "gpt-6-astra",
                (10_000_000, 1_000_000, 12_500_000, 50_000_000),
            ),
            ("gpt-6-sol", (2_000_000, 200_000, 2_500_000, 10_000_000)),
            ("gpt-6.1-sol", (2_000_000, 100_000, 2_500_000, 10_000_000)),
            ("gpt-6.1-terra", (1_000_000, 50_000, 1_250_000, 5_000_000)),
            ("gpt-6-luna", (100_000, 10_000, 125_000, 500_000)),
        ] {
            let model = models
                .iter()
                .find(|model| model.id.model.as_str() == model_id)
                .expect("GPT-6 model");
            let rates = model.estimated_api_cost_rates();

            assert_eq!(rates.uncached_input.as_micro_usd(), expected.0);
            assert_eq!(rates.cached_input.as_micro_usd(), expected.1);
            assert_eq!(
                rates
                    .cache_write_input
                    .expect("published cache-write price")
                    .as_micro_usd(),
                expected.2
            );
            assert_eq!(rates.output.as_micro_usd(), expected.3);
        }

        let model = models
            .iter()
            .find(|model| model.id.model.as_str() == "gpt-6-astra")
            .expect("Astra model");
        let rates = model.estimated_api_cost_rates();
        let usage = tau_proto::ProviderTokenUsage {
            prompt_sent_tokens: 3_000_000,
            prompt_cached_tokens: 1_000_000,
            cache: Some(Box::new(tau_proto::ProviderCacheUsage {
                read_tokens: Some(1_000_000),
                write_tokens: Some(1_000_000),
                ..tau_proto::ProviderCacheUsage::default()
            })),
            response_received_tokens: 1_000_000,
            ..tau_proto::ProviderTokenUsage::default()
        };
        assert_eq!(
            tau_proto::EstimatedApiCost::for_usage(&usage, rates).as_picodollars(),
            73_500_000_000_000
        );
    }
}

/// Proves the private route publishes only its conservative response-chain
/// capability and leaves undocumented TTL, quota, and privacy facts unknown.
#[test]
fn chatgpt_models_publish_conservative_runtime_cache_contract() {
    let model = models_for_provider(&ProviderName::new("chatgpt"))
        .into_iter()
        .find(|model| model.id.model.as_str() == "gpt-5.6-terra")
        .expect("published private model without explicit cache prices");
    let policy = model.cache_policy.expect("private cache policy");

    assert_eq!(policy.kind, tau_proto::ProviderCacheKind::ResponseChain);
    assert_eq!(policy.ttl, tau_proto::ProviderCacheTtl::Unknown);
    assert_eq!(policy.renewal, tau_proto::ProviderCacheRenewal::Recreate);
    assert_eq!(
        policy.output_floor,
        tau_proto::ProviderCacheOutputFloor::Zero
    );
    assert_eq!(
        policy.quota.requests,
        tau_proto::ProviderCacheQuotaCharge::Unknown
    );
    assert_eq!(
        policy.quota.read_tokens,
        tau_proto::ProviderCacheQuotaCharge::Unknown
    );
    assert_eq!(
        policy.quota.write_tokens,
        tau_proto::ProviderCacheQuotaCharge::Unknown
    );
    assert_eq!(
        policy.quota.output_tokens,
        tau_proto::ProviderCacheQuotaCharge::Unknown
    );
    assert_eq!(
        policy.privacy.storage,
        tau_proto::ProviderCacheStorageMode::Unknown
    );
    assert_eq!(
        policy.privacy.zero_data_retention,
        tau_proto::ProviderCacheZeroDataRetentionCompatibility::Unknown
    );
    assert_eq!(
        policy.privacy.data_residency,
        tau_proto::ProviderCacheDataResidencyEffect::Unknown
    );
    assert_eq!(
        policy.privacy.manual_deletion,
        tau_proto::ProviderCacheDeletionAvailability::Unavailable
    );
    assert_eq!(model.est_cached_input_cost_1m_usd, None);
    assert_eq!(model.est_cache_write_input_cost_1m_usd, None);
    assert_eq!(model.est_cache_storage_cost_1m_token_hour_usd, None);
}

#[derive(Default)]
/// Counts transport attempts and retains synthetic loopback request envelopes.
struct TransportCounts {
    /// Number of attempted WebSocket upgrades.
    ws_upgrade_requests: path_std_sync::atomic::AtomicUsize,
    /// Number of unexpected HTTP inference requests.
    http_post_requests: path_std_sync::atomic::AtomicUsize,
    /// Exact request envelopes sent to this synthetic peer.
    requests: path_std_sync::Mutex<Vec<serde_json::Value>>,
}

/// Bounded loopback peer used to prove WebSocket routing never falls back.
struct WsLoopbackServer {
    /// Provider base URL targeting the loopback listener.
    base_url: String,
    /// Captured transport attempt counts.
    counts: std::sync::Arc<TransportCounts>,
    /// Signals the blocking accept loop to stop.
    shutdown: std::sync::Arc<path_std_sync::atomic::AtomicBool>,
    /// Listener address used to wake accept during teardown.
    addr: std::net::SocketAddr,
    /// Joined server worker.
    worker: Option<std::thread::JoinHandle<()>>,
}

impl WsLoopbackServer {
    /// Returns the synthetic provider base URL.
    fn base_url(&self) -> String {
        self.base_url.clone()
    }

    /// Returns captured request counts.
    fn counts(&self) -> &TransportCounts {
        &self.counts
    }
}

impl Drop for WsLoopbackServer {
    fn drop(&mut self) {
        self.shutdown
            .store(true, path_std_sync_atomic::Ordering::SeqCst);
        let _ = path_std_net::TcpStream::connect(self.addr);
        if let Some(worker) = self.worker.take() {
            let result = worker.join();
            if !std::thread::panicking() {
                result.expect("join fake provider");
            }
        }
    }
}

#[derive(Clone, Copy)]
enum LoopbackResponseMode {
    Chain(&'static [incremental_compaction::Reply]),
    /// A typed size close, optionally after one transient repair and output.
    MessageSizeClose {
        /// Fail the initial socket transiently before closing its replacement.
        repair: bool,
        /// Emit accepted semantic output before the size close.
        semantic: bool,
        /// Use a native compaction item rather than assistant text.
        native: bool,
    },
    OrdinarySuccess,
    RepairThenSuccess,
    RepairThenUpgradeFailure,
    Upgrade426,
    CloseWithoutResponse,
    ContextWindowExceeded,
    DirectContextWindowExceeded,
    DirectProviderError(&'static str),
    SemanticThenClose,
    CompactErrorWithEmbeddedItem,
    CompactItemThenClose,
    CompactExactSuccess,
    CompactRepairThenSuccess,
    CompactItemThenCloseThenSuccess,
    LocalSummarySuccess,
    LocalSummaryUnusable,
    /// Clean narrative followed by reasoning whose direct parts test evidence
    /// loss.
    LocalSummaryReasoning {
        /// Reasoning array carrying the tested part.
        field: &'static str,
        /// Known refusal, valid reasoning, or future-compatible part
        /// discriminator.
        kind: &'static str,
        /// Retain the reasoning as opaque replay instead of dropping its
        /// projection.
        encrypted: bool,
    },
    CompactUnavailable,
    CompactItemThenUnavailable,
    RelayedCompactUnavailable {
        code: &'static str,
        semantic: bool,
    },
    /// Accepted native or local output followed by a canonical capacity error.
    CompactOutputThenCapacity {
        local: bool,
    },
    CompactUnavailableWithEmbeddedItem,
}

fn spawn_ws_426_server() -> WsLoopbackServer {
    spawn_loopback_server(LoopbackResponseMode::Upgrade426)
}

fn spawn_ws_disconnect_server() -> WsLoopbackServer {
    spawn_loopback_server(LoopbackResponseMode::CloseWithoutResponse)
}

fn spawn_ws_context_error_server() -> WsLoopbackServer {
    spawn_loopback_server(LoopbackResponseMode::ContextWindowExceeded)
}

fn spawn_direct_ws_context_error_server() -> WsLoopbackServer {
    spawn_loopback_server(LoopbackResponseMode::DirectContextWindowExceeded)
}

fn spawn_ws_semantic_close_server() -> WsLoopbackServer {
    spawn_loopback_server(LoopbackResponseMode::SemanticThenClose)
}

fn spawn_loopback_server(mode: LoopbackResponseMode) -> WsLoopbackServer {
    let listener = path_std_net::TcpListener::bind("127.0.0.1:0").expect("bind fake provider");
    let addr = listener.local_addr().expect("fake provider addr");
    let counts = path_std_sync::Arc::new(TransportCounts::default());
    let thread_counts = path_std_sync::Arc::clone(&counts);
    let shutdown = path_std_sync::Arc::new(path_std_sync_atomic::AtomicBool::new(false));
    let thread_shutdown = path_std_sync::Arc::clone(&shutdown);
    let worker = std::thread::spawn(move || {
        const MAX_REQUESTS: usize = 8;
        for request_index in 0..MAX_REQUESTS {
            let (mut stream, _) = listener.accept().expect("accept fake provider request");
            if thread_shutdown.load(path_std_sync_atomic::Ordering::SeqCst) {
                return;
            }
            let _ = stream.set_read_timeout(Some(path_std_time::Duration::from_secs(2)));
            if let LoopbackResponseMode::Chain(script) = mode {
                incremental_compaction::serve(stream, &thread_counts, script);
                continue;
            }
            if matches!(mode, LoopbackResponseMode::RepairThenUpgradeFailure) && 0 < request_index {
                let _ = read_bounded_http_request_head(&mut stream);
                thread_counts
                    .ws_upgrade_requests
                    .fetch_add(1, path_std_sync_atomic::Ordering::SeqCst);
                let _ = path_std_io::Write::write_all(&mut stream,
                    b"HTTP/1.1 426 Upgrade Required\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                continue;
            }
            if matches!(
                mode,
                LoopbackResponseMode::OrdinarySuccess
                    | LoopbackResponseMode::MessageSizeClose { .. }
                    | LoopbackResponseMode::RepairThenSuccess
                    | LoopbackResponseMode::RepairThenUpgradeFailure
                    | LoopbackResponseMode::ContextWindowExceeded
                    | LoopbackResponseMode::DirectContextWindowExceeded
                    | LoopbackResponseMode::DirectProviderError(_)
                    | LoopbackResponseMode::SemanticThenClose
                    | LoopbackResponseMode::CompactErrorWithEmbeddedItem
                    | LoopbackResponseMode::CompactItemThenClose
                    | LoopbackResponseMode::CompactExactSuccess
                    | LoopbackResponseMode::CompactRepairThenSuccess
                    | LoopbackResponseMode::CompactItemThenCloseThenSuccess
                    | LoopbackResponseMode::LocalSummarySuccess
                    | LoopbackResponseMode::LocalSummaryUnusable
                    | LoopbackResponseMode::LocalSummaryReasoning { .. }
                    | LoopbackResponseMode::CompactUnavailable
                    | LoopbackResponseMode::CompactItemThenUnavailable
                    | LoopbackResponseMode::RelayedCompactUnavailable { .. }
                    | LoopbackResponseMode::CompactOutputThenCapacity { .. }
                    | LoopbackResponseMode::CompactUnavailableWithEmbeddedItem
            ) {
                let Ok(mut socket) = tungstenite::accept(stream) else {
                    continue;
                };
                thread_counts
                    .ws_upgrade_requests
                    .fetch_add(1, path_std_sync_atomic::Ordering::SeqCst);
                if let Ok(tungstenite::Message::Text(request)) = socket.read() {
                    thread_counts
                        .requests
                        .lock()
                        .expect("requests")
                        .push(serde_json::from_str(&request).expect("synthetic request JSON"));
                }
                if let LoopbackResponseMode::MessageSizeClose {
                    repair,
                    semantic,
                    native,
                } = mode
                {
                    let initial_transient = repair && request_index == 0;
                    if semantic && !initial_transient {
                        let item = if native {
                            serde_json::json!({
                                "type": "compaction", "id": "cmp_size", "encrypted_content": "sealed"
                            })
                        } else {
                            serde_json::json!({
                                "type": "message", "role": "assistant",
                                "content": [{"type": "output_text", "text": "uncommitted draft"}]
                            })
                        };
                        socket.send(tungstenite::Message::Text(
                            serde_json::json!({
                                "type": "response.output_item.done", "output_index": 0, "item": item
                            }).to_string().into()
                        )).expect("semantic prelude");
                    }
                    let _ = socket.send(tungstenite::Message::Close(Some(
                        tungstenite::protocol::CloseFrame {
                            code: if initial_transient {
                                CloseCode::Error
                            } else {
                                CloseCode::Size
                            },
                            reason: "secret context_length_exceeded".into(),
                        },
                    )));
                    continue;
                }
                if let LoopbackResponseMode::CompactOutputThenCapacity { local } = mode {
                    let item = if local {
                        serde_json::json!({
                            "type": "message", "role": "assistant",
                            "content": [{"type": "output_text", "text": "private draft"}]
                        })
                    } else {
                        serde_json::json!({
                            "type": "compaction", "id": "cmp_1", "encrypted_content": "sealed"
                        })
                    };
                    for event in [
                        serde_json::json!({
                            "type": "response.output_item.done", "output_index": 0, "item": item
                        }),
                        serde_json::json!({
                            "type": "response.failed",
                            "response": {"error": {"code": "context_length_exceeded"}}
                        }),
                    ] {
                        let _ = socket.send(tungstenite::Message::Text(event.to_string().into()));
                    }
                    continue;
                }
                if matches!(
                    mode,
                    LoopbackResponseMode::CompactUnavailable
                        | LoopbackResponseMode::CompactItemThenUnavailable
                        | LoopbackResponseMode::RelayedCompactUnavailable { .. }
                        | LoopbackResponseMode::CompactUnavailableWithEmbeddedItem
                ) {
                    let item = serde_json::json!({
                        "type": "compaction", "id": "cmp_uncommitted",
                        "encrypted_content": "discard-me"
                    });
                    if matches!(
                        mode,
                        LoopbackResponseMode::CompactItemThenUnavailable
                            | LoopbackResponseMode::RelayedCompactUnavailable {
                                semantic: true,
                                ..
                            }
                    ) {
                        let _ = socket.send(tungstenite::Message::Text(
                            serde_json::json!({
                                "type": "response.output_item.done", "output_index": 0,
                                "item": item
                            })
                            .to_string()
                            .into(),
                        ));
                    }
                    let mut event = serde_json::json!({
                        "type": "error", "code": "compaction_not_supported",
                        "message": "unavailable"
                    });
                    if matches!(
                        mode,
                        LoopbackResponseMode::CompactUnavailableWithEmbeddedItem
                    ) {
                        event["item"] = item;
                        event["output_index"] = 0.into();
                    }
                    if let LoopbackResponseMode::RelayedCompactUnavailable { code, .. } = mode {
                        event["code"] = code.into();
                        for _ in 0..2 {
                            event = crate::relay::sanitized_failure(&event);
                            assert_eq!(event["error"]["code"], code);
                        }
                    }
                    let _ = socket.send(tungstenite::Message::Text(event.to_string().into()));
                    continue;
                }
                if let LoopbackResponseMode::LocalSummaryReasoning {
                    field,
                    kind,
                    encrypted,
                } = mode
                {
                    let reasoning = local_summary_reasoning_item(field, kind, encrypted);
                    for event in [
                        serde_json::json!({
                            "type": "response.output_item.done", "output_index": 0,
                            "item": {"type": "message", "id": "m1", "role": "assistant",
                                "content": [{"type": "output_text", "text": "checkpoint"}]}
                        }),
                        serde_json::json!({
                            "type": "response.output_item.done", "output_index": 1,
                            "item": reasoning
                        }),
                        serde_json::json!({
                            "type": "response.completed", "response": {"id": "final"}
                        }),
                    ] {
                        let _ = socket.send(tungstenite::Message::Text(event.to_string().into()));
                    }
                    continue;
                }
                if matches!(mode, LoopbackResponseMode::LocalSummaryUnusable) {
                    for event in [
                        serde_json::json!({
                            "type": "response.output_item.done", "output_index": 0,
                            "item": local_summary_reasoning_item("summary", "valid", true)
                        }),
                        serde_json::json!({
                            "type": "response.completed", "response": {
                                "id": "resp_unusable_summary",
                                "usage": {"input_tokens": 100, "output_tokens": 4,
                                    "input_tokens_details": {"cached_tokens": 60}}
                            }
                        }),
                    ] {
                        let _ = socket.send(tungstenite::Message::Text(event.to_string().into()));
                    }
                    continue;
                }
                if matches!(mode, LoopbackResponseMode::LocalSummarySuccess) {
                    for event in [
                        serde_json::json!({"type":"response.output_text.delta",
                            "output_index":0,"delta":"Keep the "}),
                        serde_json::json!({"type":"response.metadata",
                            "metadata":{"future_counter":17,"private":"not summary"}}),
                        serde_json::json!({"type":"response.reasoning_summary_part.added",
                            "output_index":0,"part":{"type":"future_reasoning_part"}}),
                        serde_json::json!({"type":"response.output_item.done",
                            "output_index":0,"item":{"type":"future_metadata","payload":"ignored"}}),
                        serde_json::json!({"type":"response.output_text.delta",
                            "output_index":0,"delta":"invariant."}),
                        serde_json::json!({
                            "type": "response.output_item.done", "output_index": 0,
                            "item": {"type": "message", "role": "assistant",
                                "content": [{"type": "future_part","payload":"ignored"},
                                    {"type": "output_text", "text": "Keep the invariant."}]}
                        }),
                        serde_json::json!({
                            "type": "response.completed", "response": {
                                "usage": {"input_tokens": 100, "output_tokens": 4,
                                    "input_tokens_details": {"cached_tokens": 60}}
                            }
                        }),
                    ] {
                        let _ = socket.send(tungstenite::Message::Text(event.to_string().into()));
                    }
                    continue;
                }
                if matches!(mode, LoopbackResponseMode::CompactRepairThenSuccess)
                    && request_index == 0
                {
                    let _ = socket.send(tungstenite::Message::Text(
                        serde_json::json!({"type":"error","code":"previous_response_not_found",
                            "message":"PRIVATE_COMPACT_ERROR"})
                        .to_string()
                        .into(),
                    ));
                    continue;
                }
                if matches!(
                    mode,
                    LoopbackResponseMode::OrdinarySuccess
                        | LoopbackResponseMode::RepairThenSuccess
                        | LoopbackResponseMode::RepairThenUpgradeFailure
                ) {
                    let event = if request_index == 0
                        && !matches!(mode, LoopbackResponseMode::OrdinarySuccess)
                    {
                        serde_json::json!({"type":"error","code":"previous_response_not_found","message":"PRIVATE_ERROR"})
                    } else {
                        serde_json::json!({"type":"response.completed","response":{
                            "id":"PRIVATE_RESPONSE_ID","model":"gpt-test",
                            "usage":{"input_tokens":100,"output_tokens":4,
                                "input_tokens_details":{"cached_tokens":60,"cache_write_tokens":10}}
                        }})
                    };
                    let _ = socket.send(tungstenite::Message::Text(event.to_string().into()));
                    continue;
                }
                if matches!(mode, LoopbackResponseMode::DirectContextWindowExceeded) {
                    let _ = socket.send(tungstenite::Message::Text(
                        serde_json::json!({
                            "type": "error",
                            "code": "context_length_exceeded",
                            "message": "maximum context reached"
                        })
                        .to_string()
                        .into(),
                    ));
                    continue;
                }
                if let LoopbackResponseMode::DirectProviderError(code) = mode {
                    let _ = socket.send(tungstenite::Message::Text(
                        serde_json::json!({
                            "type": "error",
                            "headers": {"Retry-After": "99"},
                            "error": {
                                "code": code,
                                "message": "private backend detail canary",
                                "headers": {"Retry-After": "12"}
                            }
                        })
                        .to_string()
                        .into(),
                    ));
                    continue;
                }
                if matches!(mode, LoopbackResponseMode::SemanticThenClose) {
                    let _ = socket.send(tungstenite::Message::Text(
                        serde_json::json!({
                            "type": "response.output_text.delta",
                            "delta": "tentative"
                        })
                        .to_string()
                        .into(),
                    ));
                    let _ = socket.close(None);
                    continue;
                }
                if matches!(mode, LoopbackResponseMode::CompactErrorWithEmbeddedItem) {
                    let _ = socket.send(tungstenite::Message::Text(
                        serde_json::json!({
                            "type": "error",
                            "code": "overloaded_error",
                            "message": "busy",
                            "output_index": 0,
                            "item": {
                                "type": "compaction",
                                "id": "cmp_ignored",
                                "encrypted_content": "must-not-be-accepted"
                            }
                        })
                        .to_string()
                        .into(),
                    ));
                    continue;
                }
                if matches!(
                    mode,
                    LoopbackResponseMode::CompactItemThenClose
                        | LoopbackResponseMode::CompactItemThenCloseThenSuccess
                ) && !(matches!(mode, LoopbackResponseMode::CompactItemThenCloseThenSuccess)
                    && 0 < request_index)
                {
                    let _ = socket.send(tungstenite::Message::Text(
                        serde_json::json!({
                            "type": "response.output_item.done",
                            "output_index": 0,
                            "item": {
                                "type": "compaction",
                                "id": "cmp_uncommitted",
                                "encrypted_content": "discard-me"
                            }
                        })
                        .to_string()
                        .into(),
                    ));
                    let _ = socket.close(None);
                    continue;
                }
                if matches!(
                    mode,
                    LoopbackResponseMode::CompactExactSuccess
                        | LoopbackResponseMode::CompactRepairThenSuccess
                        | LoopbackResponseMode::CompactItemThenCloseThenSuccess
                ) {
                    for event in [
                        serde_json::json!({"type":"response.metadata","extra":{"counter":17}}),
                        serde_json::json!({"type":"response.output_item.done","output_index":0,
                            "item":{"type":"future_metadata","payload":"ignored"}}),
                    ] {
                        let _ = socket.send(tungstenite::Message::Text(event.to_string().into()));
                    }
                    let _ = socket.send(tungstenite::Message::Text(
                        serde_json::json!({
                            "type": "response.output_item.done",
                            "output_index": 1,
                            "item": {
                                "type": "compaction",
                                "id": "cmp_committed",
                                "encrypted_content": "opaque"
                            }
                        })
                        .to_string()
                        .into(),
                    ));
                    let _ = socket.send(tungstenite::Message::Text(
                        serde_json::json!({
                            "type": "response.completed",
                            "response": {
                                "usage": {
                                    "input_tokens": 3,
                                    "output_tokens": 1
                                }
                            }
                        })
                        .to_string()
                        .into(),
                    ));
                    continue;
                }
                let _ = socket.send(tungstenite::Message::Text(
                    serde_json::json!({
                        "type": "response.completed",
                        "response": {
                            "id": "resp_prewarm",
                            "usage": {
                                "input_tokens": 1,
                                "output_tokens": 0,
                                "input_tokens_details": { "cached_tokens": 0 }
                            }
                        }
                    })
                    .to_string()
                    .into(),
                ));
                let _ = socket.read();
                let _ = socket.send(tungstenite::Message::Text(
                    serde_json::json!({
                        "type": "error",
                        "code": "context_length_exceeded",
                        "message": "maximum context reached"
                    })
                    .to_string()
                    .into(),
                ));
                continue;
            }
            let request = read_bounded_http_request_head(&mut stream);
            let request_text = std::str::from_utf8(&request).expect("ASCII HTTP request head");
            let request_line = request_text.lines().next().expect("HTTP request line");
            if request_line == "POST /backend-api/codex/responses HTTP/1.1" {
                thread_counts
                    .http_post_requests
                    .fetch_add(1, path_std_sync_atomic::Ordering::SeqCst);
                let response = concat!(
                    "HTTP/1.1 500 Internal Server Error\r\n",
                    "Content-Length: 0\r\n",
                    "Connection: close\r\n",
                    "\r\n"
                );
                path_std_io::Write::write_all(&mut stream, response.as_bytes())
                    .expect("reject unexpected HTTP fallback");
                continue;
            }
            let lower = request_text.to_ascii_lowercase();
            if request_line == "GET /backend-api/codex/responses HTTP/1.1"
                && lower.contains("\r\nupgrade: websocket\r\n")
                && lower.contains("\r\nconnection: upgrade\r\n")
            {
                thread_counts
                    .ws_upgrade_requests
                    .fetch_add(1, path_std_sync_atomic::Ordering::SeqCst);
            } else {
                panic!("unexpected fake-provider request: {request_line}");
            }
            match mode {
                LoopbackResponseMode::Upgrade426 => {
                    let response = concat!(
                        "HTTP/1.1 426 Upgrade Required\r\n",
                        "Retry-After: 999999\r\n",
                        "Content-Length: 21\r\n",
                        "Connection: close\r\n",
                        "\r\n",
                        "upgrade unavailable\n"
                    );
                    let _ = path_std_io::Write::write_all(&mut stream, response.as_bytes());
                }
                LoopbackResponseMode::CloseWithoutResponse => {}
                LoopbackResponseMode::ContextWindowExceeded
                | LoopbackResponseMode::MessageSizeClose { .. }
                | LoopbackResponseMode::OrdinarySuccess
                | LoopbackResponseMode::Chain(_)
                | LoopbackResponseMode::RepairThenSuccess
                | LoopbackResponseMode::RepairThenUpgradeFailure
                | LoopbackResponseMode::DirectContextWindowExceeded
                | LoopbackResponseMode::DirectProviderError(_)
                | LoopbackResponseMode::SemanticThenClose
                | LoopbackResponseMode::CompactErrorWithEmbeddedItem
                | LoopbackResponseMode::CompactItemThenClose
                | LoopbackResponseMode::CompactExactSuccess
                | LoopbackResponseMode::CompactRepairThenSuccess
                | LoopbackResponseMode::CompactItemThenCloseThenSuccess
                | LoopbackResponseMode::LocalSummarySuccess
                | LoopbackResponseMode::LocalSummaryUnusable
                | LoopbackResponseMode::LocalSummaryReasoning { .. }
                | LoopbackResponseMode::CompactUnavailable
                | LoopbackResponseMode::CompactItemThenUnavailable
                | LoopbackResponseMode::RelayedCompactUnavailable { .. }
                | LoopbackResponseMode::CompactOutputThenCapacity { .. }
                | LoopbackResponseMode::CompactUnavailableWithEmbeddedItem => {
                    unreachable!("handled above")
                }
            }
            assert!(
                request_index + 1 < MAX_REQUESTS,
                "fake provider request bound exhausted"
            );
        }
    });
    WsLoopbackServer {
        base_url: format!("http://{addr}/backend-api"),
        counts,
        shutdown,
        addr,
        worker: Some(worker),
    }
}

/// Reads one complete bounded HTTP request head from the loopback peer.
fn read_bounded_http_request_head(stream: &mut std::net::TcpStream) -> Vec<u8> {
    const MAX_HEAD_BYTES: usize = 16 * 1024;
    let mut head = Vec::new();
    let mut byte = [0_u8; 1];
    while head.len() < MAX_HEAD_BYTES {
        let read =
            path_std_io::Read::read(stream, &mut byte).expect("read complete HTTP request head");
        assert_ne!(read, 0, "HTTP request ended before complete head");
        head.push(byte[0]);
        if head.ends_with(b"\r\n\r\n") {
            return head;
        }
    }
    panic!("HTTP request head exceeds test bound");
}

/// Reproduces the incident: an exact WebSocket context rejection under an
/// unlimited outer budget terminates after one upstream request without replay
/// or HTTP/SSE fallback.
#[test]
fn websocket_context_rejection_bypasses_unlimited_retry_budget() {
    let server = spawn_ws_context_error_server();
    let config = test_config(server.base_url());
    let runtime = CodexRuntime::new(Arc::new(crate::test_network_policy()));
    let session_id = tau_proto::SessionId::parse("session-ws-context")
        .expect("known-safe SessionId must be valid");
    let agent_id = tau_proto::AgentId::parse("agent-ws-context").expect("agent id");
    let context = tau_proto::PromptContext::default();
    let request = test_prompt_payload(&session_id, &agent_id, &context);
    let mut abort = crate::NeverAbort;
    assert!(matches!(
        runtime.prewarm(
            &ResolvedConfig {
                native_compaction: true,
                inner: config.clone(),
            },
            session_id.as_str(),
            &request,
            &mut abort,
        ),
        PrewarmOutcome::Installed
    ));
    let mut abort = NeverAbort;
    let mut correlation = attempt_failure::AttemptCaptureCorrelation::new(LogicalAttempt::new(1));

    let error = match runtime.stream(
        "ap-ws-context",
        &config,
        &request,
        ResponseMode::Ordinary,
        &mut correlation,
        &mut abort,
        &mut |_| {},
        &mut None,
    ) {
        Ok(_) => panic!("context rejection must terminate"),
        Err(error) => error,
    };
    assert_eq!(
        error.failure_kind(),
        Some(tau_proto::ProviderFailureKind::ContextWindowExceeded)
    );
    assert_eq!(
        server
            .counts()
            .ws_upgrade_requests
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    assert_eq!(
        server
            .counts()
            .http_post_requests
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
}

/// Builds a standalone prompt whose canonical historical prefix has exactly the
/// requested JSON byte length.
fn context_with_historical_prefix_bytes(target: tau_proto::ByteCount) -> tau_proto::PromptContext {
    let mut context = tau_proto::PromptContext {
        blocks: vec![
            tau_proto::ContextBlock::UserInput(tau_proto::UserInputBlock {
                items: vec![tau_proto::ContextItem::Message(tau_proto::MessageItem {
                    provider_content: Vec::new(),
                    role: tau_proto::ContextRole::User,
                    content: vec![tau_proto::ContentPart::Text {
                        text: String::new(),
                    }],
                    phase: None,
                    responses_raw_json: None,
                })],
            }),
            tau_proto::ContextBlock::UserInput(tau_proto::UserInputBlock {
                items: vec![tau_proto::ContextItem::CompactionTrigger],
            }),
        ],
    };
    let prefix_bytes = |context: &tau_proto::PromptContext| {
        let mut prefix = context.clone();
        prefix.blocks.pop().expect("standalone trigger");
        tau_proto::ByteCount::new(
            u64::try_from(serde_json::to_vec(&prefix).expect("historical JSON").len())
                .expect("length fits u64"),
        )
    };
    let empty_bytes = prefix_bytes(&context);
    let padding = target
        .checked_sub(empty_bytes)
        .expect("target admits the fixed prompt envelope")
        .get();
    let tau_proto::ContextBlock::UserInput(block) = &mut context.blocks[0] else {
        unreachable!("fixture starts with a user block")
    };
    let tau_proto::ContextItem::Message(message) = &mut block.items[0] else {
        unreachable!("fixture starts with one message")
    };
    let tau_proto::ContentPart::Text { text } = &mut message.content[0] else {
        unreachable!("fixture message contains text")
    };
    *text = "x".repeat(usize::try_from(padding).expect("fixture padding fits usize"));
    assert_eq!(prefix_bytes(&context), target);
    context
}

/// Builds the smallest valid standalone-compaction context for production-path
/// retry and completion tests.
fn compact_trigger_context() -> tau_proto::PromptContext {
    tau_proto::PromptContext {
        blocks: vec![tau_proto::ContextBlock::UserInput(
            tau_proto::UserInputBlock {
                items: vec![tau_proto::ContextItem::CompactionTrigger],
            },
        )],
    }
}

/// Builds varied closed history before the final compaction trigger so the
/// production success path proves it copies no compacted-prefix item.
fn compact_mixed_prefix_context() -> tau_proto::PromptContext {
    let call_id = tau_proto::ToolCallId::from("call-before-compaction");
    tau_proto::PromptContext {
        blocks: vec![
            tau_proto::ContextBlock::UserInput(tau_proto::UserInputBlock {
                items: vec![
                    tau_proto::ContextItem::Message(tau_proto::MessageItem {
                        provider_content: Vec::new(),
                        role: tau_proto::ContextRole::User,
                        content: vec![tau_proto::ContentPart::Text {
                            text: "ordinary user input".to_owned(),
                        }],
                        phase: None,
                        responses_raw_json: None,
                    }),
                    tau_proto::ContextItem::Message(tau_proto::MessageItem {
                        provider_content: Vec::new(),
                        role: tau_proto::ContextRole::User,
                        content: vec![tau_proto::ContentPart::HarnessInternalText {
                            authority: tau_proto::ContextAuthority::System,
                            envelope: None,
                            text: "<agent_update>\nagent: worker\nkind: work_status\nstatus: working\n</agent_update>"
                                .to_owned(),
                        }],
                        phase: None,
                        responses_raw_json: None,
                    }),
                ],
            }),
            tau_proto::ContextBlock::AssistantResponse(tau_proto::AssistantResponseBlock {
                provider_response_id: None,
                backend: None,
                output_items: vec![tau_proto::ContextItem::ToolCall(tau_proto::ToolCallItem {
                    call_id: call_id.clone(),
                    name: tau_proto::ToolName::new("status"),
                    tool_type: tau_proto::ToolType::Function,
                    arguments: tau_proto::CborValue::Map(Vec::new()),
                    raw_arguments_json: Some("{}".to_owned()),
                    responses_envelope: None,
                })],
                usage: None,
            }),
            tau_proto::ContextBlock::ToolResults(tau_proto::ToolResultsBlock {
                items: vec![tau_proto::ToolResultItem {
                    presentation: Default::default(),
                    call_id,
                    tool_type: tau_proto::ToolType::Function,
                    status: tau_proto::ToolResultStatus::Success,
                    output: tau_proto::ToolResponse::from_cbor(&tau_proto::CborValue::Null),
                    provider_content: Vec::new(),
                }],
            }),
            tau_proto::ContextBlock::UserInput(tau_proto::UserInputBlock {
                items: vec![tau_proto::ContextItem::CompactionTrigger],
            }),
        ],
    }
}

/// A retryable transport failure before any compact item remains eligible for
/// the outer logical-request scheduler after the one transparent repair.
#[test]
fn compact_pre_progress_failure_remains_retryable() {
    let server = spawn_ws_disconnect_server();
    let config = ResolvedConfig {
        native_compaction: true,
        inner: native_compact_test_config(server.base_url()),
    };
    let runtime = CodexRuntime::new(Arc::new(crate::test_network_policy()));
    let session_id = tau_proto::SessionId::parse("session-compact-pre-progress").expect("session");
    let agent_id = tau_proto::AgentId::parse("agent-compact-pre-progress").expect("agent");
    let context = compact_trigger_context();
    let request = test_prompt_payload(&session_id, &agent_id, &context);

    let CompactOutcome::Retry {
        backend_reached, ..
    } = runtime.compact(
        "ap-compact-pre-progress",
        &config,
        &request,
        &mut NeverAbort,
    )
    else {
        panic!("pre-dispatch compact failure must remain retryable");
    };
    assert!(!backend_reached);
    assert!(
        server
            .counts()
            .ws_upgrade_requests
            .load(std::sync::atomic::Ordering::SeqCst)
            >= 1,
        "the retryable outcome follows an upgrade that failed before response.create dispatch"
    );
}

/// An error event wins before item-shaped fields in that same event can become
/// semantic progress, so the failed logical request remains retryable.
#[test]
fn compact_same_event_error_first_remains_retryable() {
    let server = spawn_loopback_server(LoopbackResponseMode::CompactErrorWithEmbeddedItem);
    let config = ResolvedConfig {
        native_compaction: true,
        inner: native_compact_test_config(server.base_url()),
    };
    let runtime = CodexRuntime::new(Arc::new(crate::test_network_policy()));
    let session_id = tau_proto::SessionId::parse("session-compact-error-first").expect("session");
    let agent_id = tau_proto::AgentId::parse("agent-compact-error-first").expect("agent");
    let context = compact_trigger_context();
    let request = test_prompt_payload(&session_id, &agent_id, &context);

    let CompactOutcome::Retry {
        decision,
        backend_reached,
        ..
    } = runtime.compact("ap-compact-error-first", &config, &request, &mut NeverAbort)
    else {
        panic!("error-first event must remain retryable");
    };
    assert_eq!(
        decision.class,
        tau_provider::retry_policy::RetryClass::Overload,
        "the embedded overloaded frame, not a later socket close, owns retry"
    );
    assert!(backend_reached);
}

/// Once the parser accepts a canonical compact item, a later retryable
/// transport failure terminalizes this paid request instead of scheduling it
/// again.
#[test]
fn compact_post_progress_failure_is_terminal() {
    let server = spawn_loopback_server(LoopbackResponseMode::CompactItemThenClose);
    let config = ResolvedConfig {
        native_compaction: true,
        inner: native_compact_test_config(server.base_url()),
    };
    let runtime = CodexRuntime::new(Arc::new(crate::test_network_policy()));
    let session_id = tau_proto::SessionId::parse("session-compact-post-progress").expect("session");
    let agent_id = tau_proto::AgentId::parse("agent-compact-post-progress").expect("agent");
    let context = compact_trigger_context();
    let request = test_prompt_payload(&session_id, &agent_id, &context);

    let CompactOutcome::Terminal {
        error,
        backend_reached: true,
    } = runtime.compact(
        "ap-compact-post-progress",
        &config,
        &request,
        &mut NeverAbort,
    )
    else {
        panic!("post-progress transport failure must terminalize");
    };
    assert_eq!(
        error
            .retry_decision()
            .expect("underlying failure remains retry-classified")
            .class,
        tau_provider::retry_policy::RetryClass::Transport
    );
    assert_eq!(
        server
            .counts()
            .ws_upgrade_requests
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "semantic progress prohibits both transparent repair and logical retry"
    );
}

/// Native opaque output and private local drafts must not grant the harness
/// capacity-retreat authority after a later structured stream error.
#[test]
fn compact_post_progress_capacity_error_revokes_recovery_authority() {
    for local in [false, true] {
        let server =
            spawn_loopback_server(LoopbackResponseMode::CompactOutputThenCapacity { local });
        let mut config = ResolvedConfig {
            native_compaction: true,
            inner: native_compact_test_config(server.base_url()),
        };
        if local {
            config = resolved_config_for_model(
                &ModelName::new("gpt-5.3-codex"),
                ResolvedCredentials::new("token".to_owned(), None),
                CodexMode::Standard,
            )
            .with_native_compaction(false);
            config.inner.base_url = server.base_url();
        }
        let runtime = CodexRuntime::new(Arc::new(crate::test_network_policy()));
        let session = tau_proto::SessionId::parse("capacity-session").expect("session");
        let agent = tau_proto::AgentId::parse("capacity-agent").expect("agent");
        let context = compact_trigger_context();
        let request = test_prompt_payload(&session, &agent, &context);
        let CompactOutcome::Terminal {
            error,
            backend_reached: true,
        } = runtime.compact("ap-capacity", &config, &request, &mut NeverAbort)
        else {
            panic!("late capacity error must terminalize");
        };
        assert_eq!(
            error.failure_kind(),
            Some(tau_proto::ProviderFailureKind::Unknown)
        );
        assert!(
            matches!(error.0.root_error(), common::LlmError::ProviderFailure(_, message)
                if message == "compaction capacity error after semantic output"),
            "expected accepted progress for local={local}: {error:?}"
        );
        assert_eq!(server.counts().requests.lock().expect("requests").len(), 1);
    }
}

/// Definitive absence authorizes fallback only before accepted native content.
/// Error fields win over an embedded item in the same event; a previously
/// accepted item instead terminalizes without downgrade or another dispatch.
#[test]
fn native_unavailable_respects_semantic_progress_and_event_ordering() {
    for (mode, eligible) in [
        (LoopbackResponseMode::CompactUnavailable, true),
        (
            LoopbackResponseMode::CompactUnavailableWithEmbeddedItem,
            true,
        ),
        (LoopbackResponseMode::CompactItemThenUnavailable, false),
    ]
    .into_iter()
    .chain(
        ["compaction_not_supported", "unsupported_compaction"]
            .into_iter()
            .flat_map(|code| {
                [false, true].map(|semantic| {
                    (
                        LoopbackResponseMode::RelayedCompactUnavailable { code, semantic },
                        !semantic,
                    )
                })
            }),
    ) {
        let server = spawn_loopback_server(mode);
        let config = ResolvedConfig {
            native_compaction: true,
            inner: native_compact_test_config(server.base_url()),
        };
        let runtime = CodexRuntime::new(Arc::new(crate::test_network_policy()));
        let session = tau_proto::SessionId::parse("native-unavailable-session").expect("session");
        let agent = tau_proto::AgentId::parse("native-unavailable-agent").expect("agent");
        let context = compact_trigger_context();
        let request = test_prompt_payload(&session, &agent, &context);
        let outcome = runtime.compact("native-unavailable", &config, &request, &mut NeverAbort);
        assert_eq!(
            matches!(outcome, CompactOutcome::RouteUnavailable { .. }),
            eligible
        );
        assert_eq!(
            matches!(outcome, CompactOutcome::Terminal { .. }),
            !eligible
        );
        assert_eq!(server.counts.requests.lock().expect("requests").len(), 1);
        let admission = runtime.acquire_compact_probe(config.inference_identity(), &mut NeverAbort);
        assert_eq!(
            matches!(admission, CompactAdmissionResult::Unavailable),
            eligible
        );
    }
}

/// Profiles opting out of native compaction lower the same immutable prefix
/// through ordinary WS, retaining tools/cache identity while replacing only the
/// trigger and disabling tool choice. The validated narrative and real usage
/// return once.
#[test]
fn codex_local_summary_preserves_ordinary_prefix_and_usage() {
    for (model, mode) in [
        ("gpt-5.3-codex", CodexMode::Standard),
        ("gpt-5.3-codex", CodexMode::LiteCompatibility),
        ("gpt-6.1-sol", CodexMode::Standard),
        ("gpt-6.2-astra", CodexMode::Standard),
        ("gpt-6.2-astra", CodexMode::LiteCompatibility),
        ("gpt-6.2-sol", CodexMode::Standard),
        ("gpt-6.2-sol", CodexMode::LiteCompatibility),
    ] {
        let server = spawn_loopback_server(LoopbackResponseMode::LocalSummarySuccess);
        let mut config = resolved_config_for_model(
            &ModelName::new(model),
            ResolvedCredentials::new("token".to_owned(), None),
            mode,
        )
        .with_native_compaction(false);
        config.inner.base_url = server.base_url();
        let runtime = CodexRuntime::new(Arc::new(crate::test_network_policy()));
        let session = tau_proto::SessionId::parse("local-summary-session").expect("session");
        let agent = tau_proto::AgentId::parse("local-summary-agent").expect("agent");
        let context = compact_mixed_prefix_context();
        let request = test_prompt_payload(&session, &agent, &context);
        let mut expected_context = context.clone();
        tau_provider::local_summary_compaction::replace_trailing_trigger(&mut expected_context)
            .expect("trailing trigger");
        let mut expected_request = test_prompt_payload(&session, &agent, &expected_context);
        expected_request.tool_choice = tau_proto::ToolChoice::None;
        let expected = serde_json::to_value(responses::build_ws_envelope(
            config.wire(),
            &expected_request,
            None,
            None,
        ))
        .expect("ordinary envelope");
        let CompactOutcome::Finished {
            output_items,
            usage,
            input_bytes,
        } = runtime.compact("local-summary", &config, &request, &mut NeverAbort)
        else {
            panic!("local summary must finish");
        };
        assert!(matches!(output_items.as_slice(),
            [tau_proto::ContextItem::LocalCompactionNarrative(item)]
                if item.narrative == "Keep the invariant."));
        assert_compaction_bytes_match_ordinary_inputs(
            &config,
            &request,
            &output_items,
            input_bytes,
        );
        let usage = usage.expect("real usage");
        assert_eq!(usage.prompt_sent_tokens, 100);
        assert_eq!(usage.prompt_cached_tokens, 60);
        assert_eq!(usage.response_received_tokens, 4);
        let requests = server.counts.requests.lock().expect("requests");
        assert_eq!(requests.as_slice(), &[expected]);
        assert_eq!(requests[0]["tool_choice"], "none");
        assert!(
            requests[0].get("max_output_tokens").is_none(),
            "Codex has no supported remote generation-cap field"
        );
    }
}

/// A completed reasoning-only summary retains accounting without becoming a
/// usable replacement or changing the failure's smaller-prefix authority.
#[test]
fn codex_local_summary_unusable_completion_preserves_accounting() {
    let server = spawn_loopback_server(LoopbackResponseMode::LocalSummaryUnusable);
    let config = ResolvedConfig {
        native_compaction: false,
        inner: test_config(server.base_url()),
    };
    let runtime = CodexRuntime::new(Arc::new(crate::test_network_policy()));
    let session = tau_proto::SessionId::parse("local-unusable-session").expect("session");
    let agent = tau_proto::AgentId::parse("local-unusable-agent").expect("agent");
    let context = compact_trigger_context();
    let request = test_prompt_payload(&session, &agent, &context);
    let CompactOutcome::Terminal {
        error,
        backend_reached: true,
    } = runtime.compact("local-unusable", &config, &request, &mut NeverAbort)
    else {
        panic!("completed reasoning-only response must be terminal");
    };
    assert_eq!(
        error.failure_kind(),
        Some(tau_proto::ProviderFailureKind::LocalSummaryUnusable)
    );
    assert_eq!(
        error.error_category(),
        tau_proto::ProviderErrorCategory::Unknown
    );
    assert_eq!(
        error.to_string(),
        "provider rejected the request (LocalSummaryUnusable)"
    );
    assert!(error.retry_decision().is_none());
    let accounting = error.response_accounting().expect("completion accounting");
    assert_eq!(
        accounting.provider_response_id.as_deref(),
        Some("resp_unusable_summary")
    );
    let usage = accounting.usage.as_ref().expect("completion usage");
    assert_eq!(usage.prompt_sent_tokens, 100);
    assert_eq!(usage.prompt_cached_tokens, 60);
    assert_eq!(usage.response_received_tokens, 4);
    assert_eq!(server.counts.requests.lock().expect("requests").len(), 1);
}

/// Compare reported measurements with independently materialized ordinary
/// requests, including opaque native replay and local synthetic-message
/// lowering.
fn assert_compaction_bytes_match_ordinary_inputs(
    config: &ResolvedConfig,
    request: &Prompt<'_>,
    output: &[tau_proto::ContextItem],
    measured: tau_proto::CompactionInputBytes,
) {
    let mut before = request.context.clone();
    let trigger = before.blocks.pop().expect("trailing trigger");
    assert!(matches!(trigger, tau_proto::ContextBlock::UserInput(block)
        if block.items == [tau_proto::ContextItem::CompactionTrigger]));
    let after = tau_proto::PromptContext {
        blocks: vec![tau_proto::ContextBlock::UserInput(
            tau_proto::UserInputBlock {
                items: output
                    .iter()
                    .map(|item| match item {
                        tau_proto::ContextItem::LocalCompactionNarrative(narrative) => {
                            let mut item = narrative.replacement_item();
                            tau_proto::project_compaction_recap(
                                &mut item,
                                tau_proto::UnixMicros::new(1_704_067_200_000_000),
                            );
                            item
                        }
                        item => item.clone(),
                    })
                    .collect(),
            },
        )],
    };
    let input_bytes = |context: &tau_proto::PromptContext| {
        let mut ordinary = test_prompt_payload(request.session_id, request.agent_id, context);
        ordinary.system_prompt = "fixed overhead must not enter the comparison";
        let envelope = serde_json::to_value(responses::build_ws_envelope(
            config.wire(),
            &ordinary,
            None,
            None,
        ))
        .expect("ordinary request");
        let input = envelope["input"].as_array().expect("input");
        let prompt_index = usize::from(config.wire().mode.is_lite_compatibility());
        if prompt_index != 0 {
            assert_eq!(input[0]["type"], "additional_tools");
        }
        assert_eq!(
            input[prompt_index]["content"][0]["text"],
            ordinary.system_prompt
        );
        serde_json::to_vec(&input[prompt_index + 1..])
            .expect("input array")
            .len() as u64
    };
    assert_eq!(measured.before, input_bytes(&before));
    assert_eq!(measured.after, input_bytes(&after));
    assert!(
        measured.after > 2,
        "replacement must not lower to an empty array"
    );
}

/// Construct exact reasoning bytes shared by the loopback peer and replay
/// oracle.
fn local_summary_reasoning_item(field: &str, kind: &str, encrypted: bool) -> serde_json::Value {
    let part = match kind {
        "refusal" => serde_json::json!({"type": "refusal", "refusal": "no"}),
        "valid" => serde_json::json!({
            "type": if field == "content" { "reasoning_text" } else { "summary_text" },
            "text": "private reasoning"
        }),
        _ => serde_json::json!({
            "type": kind, "payload": {"type": "refusal", "refusal": "opaque"}
        }),
    };
    let mut item = serde_json::json!({"type": "reasoning", "id": "r1", field: [part]});
    if encrypted {
        item["encrypted_content"] = "opaque reasoning".into();
    }
    item
}

/// LocalSummary must reject direct refusal parts before reasoning is dropped or
/// retained opaquely. The identical wire stream stays compatible in ordinary
/// inference, and unknown nested payloads and valid reasoning remain accepted.
#[test]
fn codex_local_summary_rejects_reasoning_refusal_before_projection() {
    for field in ["content", "summary"] {
        for kind in ["refusal", "future_reasoning", "valid"] {
            for encrypted in [false, true] {
                for compact in [false, true] {
                    let server =
                        spawn_loopback_server(LoopbackResponseMode::LocalSummaryReasoning {
                            field,
                            kind,
                            encrypted,
                        });
                    let mut config = resolved_config_for_model(
                        &ModelName::new("gpt-5.3-codex"),
                        ResolvedCredentials::new("token".to_owned(), None),
                        CodexMode::Standard,
                    )
                    .with_native_compaction(false);
                    config.inner.base_url = server.base_url();
                    let runtime = CodexRuntime::new(Arc::new(crate::test_network_policy()));
                    let session =
                        tau_proto::SessionId::parse("reasoning-session").expect("session");
                    let agent = tau_proto::AgentId::parse("reasoning-agent").expect("agent");
                    let context = if compact {
                        compact_trigger_context()
                    } else {
                        tau_proto::PromptContext::default()
                    };
                    let request = test_prompt_payload(&session, &agent, &context);
                    if compact {
                        let outcome = runtime.compact(
                            "reasoning-summary",
                            &config,
                            &request,
                            &mut NeverAbort,
                        );
                        if kind == "refusal" {
                            assert!(
                                matches!(outcome, CompactOutcome::Terminal { .. }),
                                "reasoning {field} refusal accepted (encrypted={encrypted})"
                            );
                        } else {
                            let CompactOutcome::Finished { output_items, .. } = outcome else {
                                panic!("compatible reasoning rejected: {field}/{kind}/{encrypted}");
                            };
                            assert!(matches!(output_items.as_slice(),
                                [tau_proto::ContextItem::LocalCompactionNarrative(item)]
                                if item.narrative == "checkpoint"));
                        }
                    } else {
                        let AttemptOutcome::Finished(result) = runtime.run_attempt(
                            "reasoning-ordinary",
                            &config,
                            &request,
                            &mut NeverAbort,
                            &mut |_| {},
                        ) else {
                            panic!("ordinary reasoning compatibility changed");
                        };
                        assert!(result.state.output_items.iter().any(|item| matches!(
                            item, crate::common::OutputItemAccumulator::Message(message)
                                if message.text == "checkpoint"
                        )));
                        if encrypted {
                            let expected =
                                local_summary_reasoning_item(field, kind, encrypted).to_string();
                            assert!(result.state.output_items.iter().any(|item| matches!(
                                item, crate::common::OutputItemAccumulator::Reasoning(item)
                                    if item.raw_json() == expected
                            )));
                        }
                    }
                    let requests = server.counts.requests.lock().expect("requests");
                    assert_eq!(requests.len(), 1, "no retry or native compact probe");
                    assert!(
                        requests[0]["input"]
                            .as_array()
                            .expect("input")
                            .iter()
                            .all(|item| item["type"] != "compaction_trigger")
                    );
                }
            }
        }
    }
}

/// Local summary never repairs inside a finite attempt, but pre-output
/// transport failures reach the bounded scheduler. Accepted semantic output
/// prohibits another paid dispatch.
#[test]
fn codex_local_summary_failure_never_repairs() {
    for mode in [
        LoopbackResponseMode::RepairThenSuccess,
        LoopbackResponseMode::SemanticThenClose,
    ] {
        let server = spawn_loopback_server(mode);
        let config = ResolvedConfig {
            native_compaction: false,
            inner: test_config(server.base_url()),
        };
        let runtime = CodexRuntime::new(Arc::new(crate::test_network_policy()));
        let session = tau_proto::SessionId::parse("local-failure-session").expect("session");
        let agent = tau_proto::AgentId::parse("local-failure-agent").expect("agent");
        let context = compact_trigger_context();
        let request = test_prompt_payload(&session, &agent, &context);
        let outcome = runtime.compact("local-failure", &config, &request, &mut NeverAbort);
        match mode {
            LoopbackResponseMode::RepairThenSuccess => assert!(matches!(
                outcome,
                CompactOutcome::Retry {
                    backend_reached: true,
                    ..
                }
            )),
            LoopbackResponseMode::SemanticThenClose => {
                assert!(matches!(outcome, CompactOutcome::Terminal { .. }));
            }
            _ => unreachable!(),
        }
        assert_eq!(server.counts.requests.lock().expect("requests").len(), 1);
    }
}

/// A failed request transport before WebSocket dispatch must reach the
/// bounded local-summary scheduler, not publish a durable terminal failure
/// after just one attempt as in the production incident.
#[test]
fn codex_local_summary_request_transport_failure_is_retryable() {
    let server = spawn_ws_disconnect_server();
    let config = ResolvedConfig {
        native_compaction: false,
        inner: test_config(server.base_url()),
    };
    let runtime = CodexRuntime::new(Arc::new(crate::test_network_policy()));
    let session = tau_proto::SessionId::parse("local-transport-session").expect("session");
    let agent = tau_proto::AgentId::parse("local-transport-agent").expect("agent");
    let context = compact_trigger_context();
    let request = test_prompt_payload(&session, &agent, &context);
    let CompactOutcome::Retry {
        decision,
        backend_reached,
        ..
    } = runtime.compact("local-transport", &config, &request, &mut NeverAbort)
    else {
        panic!("pre-dispatch request transport failure must reach the scheduler");
    };
    assert!(!backend_reached);
    assert_eq!(
        decision.class,
        tau_provider::retry_policy::RetryClass::Transport
    );
    assert_eq!(
        server
            .counts()
            .http_post_requests
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    assert!(
        server
            .counts()
            .requests
            .lock()
            .expect("requests")
            .is_empty()
    );
}

/// Cancellation while receiving an ordinary or compact response preserves
/// the typed outcome without warning that the WebSocket path failed.
#[test]
fn active_cancellation_is_not_a_transport_warning() {
    struct CancelOnUpdate(Arc<path_std_sync_atomic::AtomicBool>);
    impl TurnAbort for CancelOnUpdate {
        fn is_aborted(&mut self) -> bool {
            self.0.load(path_std_sync_atomic::Ordering::SeqCst)
        }
        fn register_waker(&mut self, _: Arc<dyn Fn() + Send + Sync>) -> Box<dyn TurnAbortWaker> {
            Box::new(NeverAbortWaker)
        }
    }
    for compact in [false, true] {
        let server = spawn_loopback_server(if compact {
            LoopbackResponseMode::CompactExactSuccess
        } else {
            LoopbackResponseMode::LocalSummarySuccess
        });
        let config = ResolvedConfig {
            native_compaction: true,
            inner: native_compact_test_config(server.base_url()),
        };
        let runtime = CodexRuntime::new(Arc::new(crate::test_network_policy()));
        let session = tau_proto::SessionId::parse("active-cancel").expect("session");
        let agent = tau_proto::AgentId::parse("agent-cancel").expect("agent");
        let context = if compact {
            compact_trigger_context()
        } else {
            tau_proto::PromptContext::default()
        };
        let request = test_prompt_payload(&session, &agent, &context);
        let trace = TraceWriter::default();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_writer({
                let trace = trace.clone();
                move || trace.clone()
            })
            .finish();
        let canceled = Arc::new(path_std_sync_atomic::AtomicBool::new(false));
        let mut abort = CancelOnUpdate(Arc::clone(&canceled));
        tracing::subscriber::with_default(subscriber, || {
            if compact {
                let outcome = runtime.compact_numbered_with_progress(
                    "ap-compact-cancel",
                    LogicalAttempt::new(1),
                    &config,
                    CompactPrompt {
                        request: &request,
                        summary_time: tau_proto::UnixMicros::default(),
                    },
                    &mut abort,
                    &mut |_| canceled.store(true, path_std_sync_atomic::Ordering::SeqCst),
                );
                assert!(matches!(
                    outcome,
                    CompactOutcome::Canceled {
                        backend_reached: true
                    }
                ));
            } else {
                let outcome = runtime.run_attempt(
                    "ap-ordinary-cancel",
                    &config,
                    &request,
                    &mut abort,
                    &mut |update| {
                        if matches!(update, StreamUpdate::Response(_)) {
                            canceled.store(true, path_std_sync_atomic::Ordering::SeqCst);
                        }
                    },
                );
                assert!(matches!(outcome, AttemptOutcome::Canceled { .. }));
            }
        });
        let bytes = trace.0.lock().expect("trace");
        let warnings = String::from_utf8_lossy(&bytes);
        assert!(!warnings.contains("WS path failed"), "{warnings}");
    }
}

/// Native compact success remains exactly one canonical compaction item
/// followed by `response.completed`.
#[test]
fn compact_exact_success_returns_one_item() {
    let server = spawn_loopback_server(LoopbackResponseMode::CompactExactSuccess);
    let config = ResolvedConfig {
        native_compaction: true,
        inner: native_compact_test_config(server.base_url()),
    };
    let runtime = CodexRuntime::new(Arc::new(crate::test_network_policy()));
    let session_id = tau_proto::SessionId::parse("session-compact-exact-success").expect("session");
    let agent_id = tau_proto::AgentId::parse("agent-compact-exact-success").expect("agent");
    let context = compact_mixed_prefix_context();
    let request = test_prompt_payload(&session_id, &agent_id, &context);

    let trace_output = TraceWriter::default();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .without_time()
        .with_ansi(false)
        .with_writer({
            let trace_output = trace_output.clone();
            move || trace_output.clone()
        })
        .finish();
    let outcome = tracing::subscriber::with_default(subscriber, || {
        runtime.compact(
            "ap-compact-exact-success",
            &config,
            &request,
            &mut NeverAbort,
        )
    });
    let CompactOutcome::Finished {
        output_items,
        usage,
        input_bytes,
    } = outcome
    else {
        panic!("exact native compact response must finish");
    };
    assert!(matches!(
        output_items.as_slice(),
        [tau_proto::ContextItem::Compaction(_)]
    ));
    assert!(usage.is_some(), "provider usage survives exact success");
    assert_compaction_bytes_match_ordinary_inputs(&config, &request, &output_items, input_bytes);
    let trace =
        String::from_utf8(trace_output.0.lock().expect("trace lock").clone()).expect("UTF-8 trace");
    assert_eq!(
        trace.matches("provider backend stage observation").count(),
        1
    );
    assert!(trace.contains("outcome=\"completed\""), "{trace}");
    assert!(trace.contains("transport=\"websocket\""), "{trace}");
}

/// Both native wire modes reject malformed trigger blocks before any upgrade,
/// without poisoning admission for the next valid standalone request.
#[test]
fn native_compact_rejects_malformed_triggers_before_dispatch() {
    use tau_proto::{ContextBlock, ContextItem, UserInputBlock};

    use crate::responses::ResponsesMode;

    for mode in [ResponsesMode::Standard, ResponsesMode::LiteCompatibility] {
        let server = spawn_loopback_server(LoopbackResponseMode::CompactExactSuccess);
        let mut config = ResolvedConfig {
            native_compaction: true,
            inner: native_compact_test_config(server.base_url()),
        };
        config.inner.mode = mode;
        let runtime = CodexRuntime::new(Arc::new(crate::test_network_policy()));
        let session = tau_proto::SessionId::parse("invalid-trigger-session").expect("session");
        let agent = tau_proto::AgentId::parse("invalid-trigger-agent").expect("agent");
        let valid = compact_mixed_prefix_context();
        let mut missing = valid.clone();
        missing.blocks.pop();
        let mut duplicated = valid.clone();
        duplicated
            .blocks
            .push(valid.blocks.last().expect("valid trigger block").clone());
        let mut non_final = valid.clone();
        non_final.blocks.push(valid.blocks[0].clone());
        let mut mixed = valid.clone();
        let ContextBlock::UserInput(block) = mixed.blocks.last_mut().expect("mixed trigger block")
        else {
            unreachable!()
        };
        let ContextBlock::UserInput(prefix) = &valid.blocks[0] else {
            unreachable!()
        };
        block.items.insert(0, prefix.items[0].clone());
        let mut assistant = missing.clone();
        let ContextBlock::AssistantResponse(block) = &mut assistant.blocks[1] else {
            unreachable!()
        };
        block.output_items.push(ContextItem::CompactionTrigger);
        assistant
            .blocks
            .push(ContextBlock::UserInput(UserInputBlock { items: vec![] }));
        for context in [missing, duplicated, non_final, mixed, assistant] {
            let request = test_prompt_payload(&session, &agent, &context);
            let CompactOutcome::Terminal {
                error,
                backend_reached: false,
            } = runtime.compact("invalid-trigger", &config, &request, &mut NeverAbort)
            else {
                panic!("malformed native context must reject locally");
            };
            assert!(matches!(error.0, common::LlmError::InvalidResponse(_)));
            assert_eq!(
                server
                    .counts()
                    .ws_upgrade_requests
                    .load(std::sync::atomic::Ordering::SeqCst),
                0
            );
        }
        let request = test_prompt_payload(&session, &agent, &valid);
        assert!(matches!(
            runtime.compact("valid-trigger", &config, &request, &mut NeverAbort),
            CompactOutcome::Finished { .. }
        ));
        let requests = server.counts.requests.lock().expect("requests");
        assert_eq!(requests.len(), 1);
        let input = requests[0]["input"].as_array().expect("input");
        assert_eq!(
            input.last().expect("final input")["type"],
            "compaction_trigger"
        );
        assert_eq!(
            input
                .iter()
                .filter(|item| item["type"] == "compaction_trigger")
                .count(),
            1
        );
    }
}

/// Every Codex route defaults to the existing native WebSocket
/// compactor and accepts exactly one opaque replacement without copied history.
#[test]
fn catalog_and_future_models_default_to_native_compaction() {
    for mode in [CodexMode::Standard, CodexMode::LiteCompatibility] {
        let provider = ProviderName::new("work-chatgpt");
        let mut catalog = models_for_provider_mode(&provider, mode);
        catalog.push(model_info(&provider, "future-model", mode));
        for info in catalog {
            let model = &info.id.model;
            let threshold = info
                .standalone_compaction_threshold
                .expect("native default");
            assert!(info.supports_standalone_compaction);
            assert!(
                threshold.get() > 0 && threshold <= info.max_input_tokens.expect("input ceiling"),
                "{model}"
            );
            let server = spawn_loopback_server(LoopbackResponseMode::CompactExactSuccess);
            let mut config = resolved_config_for_provider_model(
                &provider,
                model,
                ResolvedCredentials::new("token".to_owned(), None),
                mode,
            );
            config.inner.base_url = server.base_url();
            let runtime = CodexRuntime::new(Arc::new(crate::test_network_policy()));
            let session_id = tau_proto::SessionId::parse("session-astra-compact").expect("session");
            let agent_id = tau_proto::AgentId::parse("agent-astra-compact").expect("agent");
            let context = compact_mixed_prefix_context();
            let mut request = test_prompt_payload(&session_id, &agent_id, &context);
            request.compaction = Some(tau_proto::PromptCompactionContext {
                compact_threshold: Some(threshold),
            });
            let CompactOutcome::Finished {
                output_items,
                usage,
                ..
            } = runtime.compact("ap-astra-compact", &config, &request, &mut NeverAbort)
            else {
                panic!("{model} native compact response must finish");
            };
            assert!(matches!(
                output_items.as_slice(),
                [tau_proto::ContextItem::Compaction(_)]
            ));
            assert!(usage.is_some());
            assert_eq!(
                server
                    .counts()
                    .ws_upgrade_requests
                    .load(std::sync::atomic::Ordering::SeqCst),
                1
            );
            let requests = server.counts.requests.lock().expect("requests");
            assert_eq!(requests.len(), 1);
            assert!(requests[0].get("context_management").is_none(), "{model}");
            let input = requests[0]["input"].as_array().expect("input");
            assert_eq!(
                input.last().expect("trigger")["type"],
                "compaction_trigger",
                "{model}"
            );
            let metadata = &requests[0]["client_metadata"];
            assert_eq!(
                metadata["ws_request_header_x_openai_internal_codex_responses_lite"].as_str(),
                effective_mode(model.as_str(), mode)
                    .is_lite_compatibility()
                    .then_some("true")
            );
        }
    }
}

/// Terminalizing one post-progress failure does not poison explicit recovery:
/// a later user-owned request pays for and dispatches a distinct successful
/// compact operation.
#[test]
fn compact_explicit_new_request_dispatches_after_post_progress_failure() {
    let server = spawn_loopback_server(LoopbackResponseMode::CompactItemThenCloseThenSuccess);
    let config = ResolvedConfig {
        native_compaction: true,
        inner: native_compact_test_config(server.base_url()),
    };
    let runtime = CodexRuntime::new(Arc::new(crate::test_network_policy()));
    let session_id =
        tau_proto::SessionId::parse("session-compact-explicit-retry").expect("session");
    let agent_id = tau_proto::AgentId::parse("agent-compact-explicit-retry").expect("agent");
    let context = compact_trigger_context();
    let request = test_prompt_payload(&session_id, &agent_id, &context);

    assert!(matches!(
        runtime.compact(
            "ap-compact-explicit-first",
            &config,
            &request,
            &mut NeverAbort
        ),
        CompactOutcome::Terminal { .. }
    ));
    assert!(matches!(
        runtime.compact(
            "ap-compact-explicit-second",
            &config,
            &request,
            &mut NeverAbort
        ),
        CompactOutcome::Finished { .. }
    ));
    assert_eq!(
        server
            .counts()
            .ws_upgrade_requests
            .load(std::sync::atomic::Ordering::SeqCst),
        2,
        "explicit recovery owns a distinct second paid request"
    );
}

/// Large fixed system material may make the actual wire frame numerically
/// larger than token-window metadata; only the provider owns token rejection.
#[test]
fn compact_large_fixed_material_reaches_canonical_context_rejection_once() {
    let server = spawn_direct_ws_context_error_server();
    let mut config = native_compact_test_config(server.base_url());
    config.raw_context_window = tau_proto::TokenCount::new(1_000);
    let session_id =
        tau_proto::SessionId::parse("session-compact-provider-limit").expect("session id");
    let agent_id = tau_proto::AgentId::parse("agent-compact-provider-limit").expect("agent id");
    let context = context_with_historical_prefix_bytes(tau_proto::ByteCount::new(500));
    let system_prompt = "s".repeat(8_000);
    let mut request = test_prompt_payload(&session_id, &agent_id, &context);
    request.system_prompt = &system_prompt;
    assert!(
        responses::compact_ws_request_bytes(&config, &request)
            .expect("measure actual compact frame")
            > config.raw_context_window.get()
    );
    let runtime = CodexRuntime::new(Arc::new(crate::test_network_policy()));
    let mut abort = NeverAbort;

    let CompactOutcome::Terminal {
        error,
        backend_reached,
    } = runtime.compact(
        "ap-compact-provider-limit",
        &ResolvedConfig {
            native_compaction: true,
            inner: config,
        },
        &request,
        &mut abort,
    )
    else {
        panic!("canonical context rejection must terminate compact dispatch")
    };
    assert!(backend_reached);
    assert_eq!(
        error.failure_kind(),
        Some(tau_proto::ProviderFailureKind::ContextWindowExceeded)
    );
    assert_eq!(
        server
            .counts()
            .ws_upgrade_requests
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    assert_eq!(
        server
            .counts()
            .http_post_requests
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
}

/// Use the model pinned in native compaction fixtures.
fn native_compact_test_config(base_url: String) -> responses::ResponsesConfig {
    let mut config = test_config(base_url);
    config.model_id = "gpt-5.6-sol".to_owned();
    config
}

pub(crate) fn test_config(base_url: String) -> responses::ResponsesConfig {
    responses::ResponsesConfig {
        application_idle_timeout: super::responses::DEFAULT_PROVIDER_STREAM_IDLE_TIMEOUT,
        profile_namespace: tau_proto::ProviderName::new("chatgpt"),
        mode: responses::ResponsesMode::Standard,
        base_url,
        api_key: "token".to_owned(),
        model_id: "gpt-5.3-codex".to_owned(),
        raw_context_window: DEFAULT_RAW_CONTEXT_WINDOW,
        account_id: Some("account".to_owned()),
        supports_reasoning_effort: false,
        supports_reasoning_summary: false,
        supports_verbosity: false,
        supports_encrypted_reasoning: false,
        supports_compaction: true,
        forwarded_socket: None,
        supports_prompt_cache_key: false,
    }
}

fn test_prompt_payload<'a>(
    session_id: &'a tau_proto::SessionId,
    agent_id: &'a tau_proto::AgentId,
    context: &'a tau_proto::PromptContext,
) -> common::PromptPayload<'a> {
    common::PromptPayload {
        system_prompt: "",
        context,
        hosted_tools: &[],
        tools: &[],
        params: tau_proto::ModelParams::default(),
        tool_choice: tau_proto::ToolChoice::Auto,
        compaction: None,
        originator: &tau_proto::PromptOriginator::User,
        session_id,
        agent_id,
        debug_provider_requests: false,
    }
}

/// Production finite attempts expose exact send/repair counts and private
/// correlation without changing the scheduler's single dispatch notification or
/// creating additional provider requests.
#[test]
fn cache_diagnostics_ordinary_success_and_repair_preserve_transport_work() {
    for (mode, dispatches, upgrades, success, repair) in [
        (LoopbackResponseMode::OrdinarySuccess, 1, 1, true, false),
        (LoopbackResponseMode::RepairThenSuccess, 2, 2, true, true),
        (
            LoopbackResponseMode::RepairThenUpgradeFailure,
            1,
            2,
            false,
            true,
        ),
        (LoopbackResponseMode::Upgrade426, 0, 1, false, false),
        (
            LoopbackResponseMode::DirectContextWindowExceeded,
            1,
            1,
            false,
            false,
        ),
        (LoopbackResponseMode::SemanticThenClose, 1, 1, false, false),
    ] {
        let server = spawn_loopback_server(mode);
        let mut config = ResolvedConfig {
            native_compaction: true,
            inner: test_config(server.base_url()),
        };
        config.inner.api_key = "CACHE_CAPTURE_CREDENTIAL_CANARY".to_owned();
        config.inner.account_id = Some("CACHE_CAPTURE_ACCOUNT_CANARY".to_owned());
        let runtime = CodexRuntime::new(Arc::new(crate::test_network_policy()));
        let session = tau_proto::SessionId::parse("cache-session").expect("session identity");
        let agent = tau_proto::AgentId::parse("cache-agent").expect("agent identity");
        let context = tau_proto::PromptContext::default();
        let mut request = test_prompt_payload(&session, &agent, &context);
        request.debug_provider_requests = true;
        let mut notifications = 0;
        let (outcome, rows) = cache_capture_tests::capture(|| {
            runtime.run_attempt_numbered(
                "cache-prompt",
                LogicalAttempt::new(3),
                &config,
                &request,
                &mut NeverAbort,
                &mut |update| {
                    if matches!(update, StreamUpdate::Dispatched(_)) {
                        notifications += 1;
                    }
                },
            )
        });
        assert_eq!(rows.len(), dispatches + 1);
        let end = rows.last().expect("attempt end");
        assert_eq!(end["record_kind"], "attempt_end");
        assert_eq!(end["logical_attempt"], 3);
        assert!(end["harness_provider_attempt"].is_null());
        assert_eq!(end["dispatch_count"], dispatches);
        assert_eq!(end["repair_used"], repair);
        assert_eq!(
            end["semantic_progress"],
            matches!(mode, LoopbackResponseMode::SemanticThenClose)
        );
        let failure_kind = match mode {
            LoopbackResponseMode::Upgrade426 | LoopbackResponseMode::RepairThenUpgradeFailure => {
                Some(tau_proto::ProviderFailureKind::RequestRejected)
            }
            LoopbackResponseMode::DirectContextWindowExceeded => {
                Some(tau_proto::ProviderFailureKind::ContextWindowExceeded)
            }
            _ => None,
        };
        assert_eq!(
            end["failure_class"],
            serde_json::to_value(failure_kind).expect("typed failure kind")
        );
        assert_eq!(
            end["outcome"],
            if success {
                "success"
            } else if dispatches == 0 {
                "pre_dispatch_failure"
            } else {
                "error"
            }
        );
        assert!(end["reported_eligibility"].is_null());
        assert_eq!(notifications, usize::from(dispatches > 0));
        assert_eq!(
            server
                .counts()
                .ws_upgrade_requests
                .load(std::sync::atomic::Ordering::SeqCst),
            upgrades
        );
        assert_eq!(
            server
                .counts()
                .http_post_requests
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        for (index, row) in rows[..dispatches].iter().enumerate() {
            assert_eq!(row["attempt_id"], end["attempt_id"]);
            assert_eq!(row["producer_run_id"], end["producer_run_id"]);
            assert_eq!(row["wire_dispatch_index"], index + 1);
            assert_eq!(row["repair_used"], index > 0);
            assert!(
                row["request_bytes"]
                    .as_u64()
                    .expect("observed request size")
                    > 0
            );
        }
        if success {
            let AttemptOutcome::Finished(result) = outcome else {
                panic!("successful fixture")
            };
            assert_eq!(
                serde_json::to_value(result.debug_capture.attempt_id).expect("capture identity"),
                end["attempt_id"]
            );
            assert_eq!(
                result.debug_capture.wire_dispatch_index,
                Some(dispatches as u64)
            );
            assert_eq!(end["reported_usage"]["read_tokens"], 60);
            assert_eq!(end["attribution_status"], "unsupported_shape");
            assert_eq!(end["capabilities"]["raw_attribution"], false);
        }
        if dispatches == 2 {
            assert_eq!(rows[1]["repair_reason"], "stale_response");
            assert_eq!(rows[1]["connection_state"], "replaced");
            assert_eq!(rows[1]["request_form"], "repair_full");
            assert_ne!(rows[0]["connection_epoch"], rows[1]["connection_epoch"]);
        }
        let text = serde_json::to_string(&rows).expect("scalar rows");
        for secret in [
            "PRIVATE_RESPONSE_ID",
            "PRIVATE_ERROR",
            config.inner.api_key.as_str(),
            config.inner.base_url.as_str(),
        ] {
            assert!(
                !text.contains(secret),
                "metadata leaked private provider data"
            );
        }
    }
}

/// Non-generating backend warm calls retain private operation attribution and
/// observed usage without inventing prompts, ordinals, raw captures or traffic.
#[test]
fn cache_diagnostics_warm_operation_has_no_prompt_or_exact_capture() {
    for (mode, dispatches, success, repair) in [
        (LoopbackResponseMode::OrdinarySuccess, 1, true, false),
        (LoopbackResponseMode::RepairThenSuccess, 2, true, true),
        (
            LoopbackResponseMode::RepairThenUpgradeFailure,
            1,
            false,
            true,
        ),
        (LoopbackResponseMode::Upgrade426, 0, false, false),
        (
            LoopbackResponseMode::DirectContextWindowExceeded,
            1,
            false,
            false,
        ),
    ] {
        for explicit in [false, true] {
            let server = spawn_loopback_server(mode);
            let mut config = ResolvedConfig {
                native_compaction: true,
                inner: test_config(server.base_url()),
            };
            config.inner.api_key = "PRIVATE_WARM_TOKEN".to_owned();
            let runtime = CodexRuntime::new(Arc::new(crate::test_network_policy()));
            let session = tau_proto::SessionId::parse("warm-session").expect("session");
            let agent = tau_proto::AgentId::parse("warm-agent").expect("agent");
            let context = tau_proto::PromptContext::default();
            let mut request = test_prompt_payload(&session, &agent, &context);
            request.debug_provider_requests = true;
            let refresh =
                tau_proto::ProviderCacheRefreshId::parse("pcr-existing-refresh").expect("refresh");
            let (outcome, rows) = cache_capture_tests::capture(|| {
                runtime.prewarm_operation(
                    &config,
                    session.as_str(),
                    &request,
                    explicit.then_some(&refresh),
                    &mut NeverAbort,
                )
            });
            assert_eq!(matches!(outcome, PrewarmOutcome::Installed), success);
            assert_eq!(rows.len(), dispatches + 1);
            let end = rows.last().expect("backend attempt end");
            assert_eq!(end["dispatch_count"], dispatches);
            assert_eq!(end["repair_used"], repair);
            assert_eq!(
                end["outcome"],
                if success {
                    "success"
                } else if dispatches == 0 {
                    "pre_dispatch_failure"
                } else {
                    "error"
                }
            );
            for row in &rows {
                assert_eq!(row["operation"], "cache_refresh");
                assert!(row["agent_prompt_id"].is_null());
                assert!(row["logical_attempt"].is_null());
                assert!(row["harness_provider_attempt"].is_null());
                assert_eq!(row["capabilities"]["exact_request"], false);
                assert_eq!(row["capabilities"]["exact_response"], false);
                assert_eq!(row["attempt_id"], end["attempt_id"]);
                if explicit {
                    assert_eq!(row["operation_id"], refresh.as_str());
                } else {
                    assert!(
                        tau_proto::CacheOperationId::parse(
                            row["operation_id"].as_str().expect("operation")
                        )
                        .is_some()
                    );
                }
            }
            if success {
                assert_eq!(end["reported_usage"]["read_tokens"], 60);
                assert_eq!(end["reported_usage"]["input_tokens"], 100);
                assert_eq!(end["attribution_status"], "unsupported_shape");
            }
            for (index, row) in rows[..dispatches].iter().enumerate() {
                assert_eq!(row["wire_dispatch_index"], index + 1);
                assert_eq!(row["previous_response_present"], false);
            }
            assert_eq!(
                server
                    .counts()
                    .ws_upgrade_requests
                    .load(path_std_sync_atomic::Ordering::SeqCst),
                if repair { 2 } else { 1 }
            );
            assert_eq!(
                server
                    .counts()
                    .http_post_requests
                    .load(path_std_sync_atomic::Ordering::SeqCst),
                0
            );
            let text = serde_json::to_string(&rows).expect("scalar records");
            for private in [
                "PRIVATE_RESPONSE_ID",
                "PRIVATE_WARM_TOKEN",
                "PRIVATE_ERROR",
                config.inner.base_url.as_str(),
            ] {
                assert!(!text.contains(private), "warm metadata leaked private data");
            }
        }
    }
}

/// Warm metadata honors durability and frozen opt-out; cancellation before
/// connection remains a zero-dispatch backend outcome, without new traffic.
#[test]
fn cache_diagnostics_warm_policy_and_cancellation() {
    /// Local fixed abort authority, unrelated to diagnostic state.
    struct FixedAbort(bool);
    impl TurnAbort for FixedAbort {
        fn is_aborted(&mut self) -> bool {
            self.0
        }
        fn register_waker(
            &mut self,
            _: Arc<dyn Fn() + Send + Sync + 'static>,
        ) -> Box<dyn TurnAbortWaker> {
            Box::new(NeverAbortWaker)
        }
    }
    for (durable, enabled, canceled) in [
        (true, true, true),
        (true, false, false),
        (false, true, false),
    ] {
        let server = spawn_loopback_server(LoopbackResponseMode::OrdinarySuccess);
        let config = ResolvedConfig {
            native_compaction: true,
            inner: test_config(server.base_url()),
        };
        let runtime = CodexRuntime::new(Arc::new(crate::test_network_policy()));
        runtime.initialize_cache_diagnostics(BTreeMap::from([(
            config.inner.profile_namespace.clone(),
            if enabled {
                CacheDiagnostics::Metadata
            } else {
                CacheDiagnostics::Off
            },
        )]));
        let session = tau_proto::SessionId::parse("warm-policy-session").expect("session");
        let agent = tau_proto::AgentId::parse("warm-policy-agent").expect("agent");
        let context = tau_proto::PromptContext::default();
        let mut request = test_prompt_payload(&session, &agent, &context);
        request.debug_provider_requests = durable;
        let (outcome, rows) = cache_capture_tests::capture(|| {
            runtime.prewarm(
                &config,
                session.as_str(),
                &request,
                &mut FixedAbort(canceled),
            )
        });
        if canceled {
            assert!(matches!(outcome, PrewarmOutcome::Canceled));
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["outcome"], "canceled");
            assert_eq!(rows[0]["dispatch_count"], 0);
            assert_eq!(
                server
                    .counts()
                    .ws_upgrade_requests
                    .load(path_std_sync_atomic::Ordering::SeqCst),
                0
            );
        } else {
            assert!(matches!(outcome, PrewarmOutcome::Installed));
            assert!(rows.is_empty());
            assert_eq!(
                server
                    .counts()
                    .ws_upgrade_requests
                    .load(path_std_sync_atomic::Ordering::SeqCst),
                1
            );
        }
    }
}

/// Native compaction summaries describe the final typed outcome and existing
/// ordinal without adding dispatches, retaining raw output, or enabling retry
/// after semantic compact progress.
#[test]
fn cache_diagnostics_compact_outcomes_preserve_dispatch_and_progress() {
    for (mode, dispatches, success, progress, repair) in [
        (LoopbackResponseMode::Upgrade426, 0, false, false, false),
        (
            LoopbackResponseMode::CompactExactSuccess,
            1,
            true,
            true,
            false,
        ),
        (
            LoopbackResponseMode::CompactRepairThenSuccess,
            2,
            true,
            true,
            true,
        ),
        (
            LoopbackResponseMode::RepairThenUpgradeFailure,
            1,
            false,
            false,
            true,
        ),
        (
            LoopbackResponseMode::CompactErrorWithEmbeddedItem,
            1,
            false,
            false,
            false,
        ),
        (
            LoopbackResponseMode::CompactItemThenClose,
            1,
            false,
            true,
            false,
        ),
        (
            LoopbackResponseMode::DirectContextWindowExceeded,
            1,
            false,
            false,
            false,
        ),
    ] {
        let server = spawn_loopback_server(mode);
        let mut config = ResolvedConfig {
            native_compaction: true,
            inner: native_compact_test_config(server.base_url()),
        };
        config.inner.api_key = "PRIVATE_COMPACT_ACCESS_TOKEN".to_owned();
        let runtime = CodexRuntime::new(Arc::new(crate::test_network_policy()));
        let session = tau_proto::SessionId::parse("compact-cache-session").expect("session");
        let agent = tau_proto::AgentId::parse("compact-cache-agent").expect("agent");
        let context = compact_trigger_context();
        let mut request = test_prompt_payload(&session, &agent, &context);
        request.debug_provider_requests = true;
        let (outcome, rows) = cache_capture_tests::capture(|| {
            runtime.compact_numbered(
                "compact-cache-prompt",
                LogicalAttempt::new(4),
                &config,
                &request,
                &mut NeverAbort,
            )
        });
        assert_eq!(matches!(outcome, CompactOutcome::Finished { .. }), success);
        assert_eq!(rows.len(), dispatches + 1);
        let end = rows.last().expect("one attempt end");
        assert_eq!(end["record_kind"], "attempt_end");
        assert_eq!(end["operation"], "standalone_compaction");
        assert_eq!(end["operation_id"], "compact-cache-prompt");
        assert_eq!(end["logical_attempt"], 4);
        assert!(end["harness_provider_attempt"].is_null());
        assert_eq!(end["dispatch_count"], dispatches);
        assert_eq!(end["repair_used"], repair);
        assert_eq!(end["semantic_progress"], progress);
        assert_eq!(end["capabilities"]["exact_request"], true);
        assert_eq!(end["capabilities"]["exact_response"], true);
        assert_eq!(end["capabilities"]["raw_attribution"], false);
        assert_eq!(
            end["outcome"],
            if success {
                "success"
            } else if dispatches == 0 {
                "pre_dispatch_failure"
            } else {
                "error"
            }
        );
        assert_eq!(
            end["successful_dispatch_index"],
            if success {
                serde_json::json!(dispatches)
            } else {
                serde_json::Value::Null
            }
        );
        if success {
            assert_eq!(end["reported_usage"]["input_tokens"], 3);
            assert_eq!(end["reported_usage"]["output_tokens"], 1);
            assert!(end["reported_usage"]["read_tokens"].is_null());
            assert_eq!(end["attribution_status"], "unsupported_shape");
        }
        if matches!(mode, LoopbackResponseMode::DirectContextWindowExceeded) {
            assert_eq!(
                end["failure_class"],
                serde_json::to_value(tau_proto::ProviderFailureKind::ContextWindowExceeded)
                    .expect("failure kind")
            );
        }
        for (index, row) in rows[..dispatches].iter().enumerate() {
            assert_eq!(row["operation"], "standalone_compaction");
            assert_eq!(row["attempt_id"], end["attempt_id"]);
            assert_eq!(row["wire_dispatch_index"], index + 1);
            assert_eq!(row["previous_response_present"], false);
        }
        assert_eq!(
            server
                .counts()
                .ws_upgrade_requests
                .load(path_std_sync_atomic::Ordering::SeqCst),
            if repair { 2 } else { 1 }
        );
        assert_eq!(
            server
                .counts()
                .http_post_requests
                .load(path_std_sync_atomic::Ordering::SeqCst),
            0
        );
        let text = serde_json::to_string(&rows).expect("scalar rows");
        for private in [
            "opaque",
            "cmp_committed",
            "discard-me",
            "PRIVATE_COMPACT_ERROR",
            config.inner.api_key.as_str(),
            config.inner.base_url.as_str(),
        ] {
            assert!(
                !text.contains(private),
                "metadata leaked private compact data"
            );
        }
    }
}

/// Admission rejection and cancellation still produce zero-dispatch summaries;
/// opted-out and ephemeral calls produce none without altering compact work.
#[test]
fn cache_diagnostics_compact_policy_and_local_exits() {
    /// Fixed cancellation authority for before-admission coverage.
    struct FixedAbort {
        /// Whether this operation is already canceled.
        canceled: bool,
    }
    impl TurnAbort for FixedAbort {
        fn is_aborted(&mut self) -> bool {
            self.canceled
        }
        fn register_waker(
            &mut self,
            _: Arc<dyn Fn() + Send + Sync + 'static>,
        ) -> Box<dyn TurnAbortWaker> {
            Box::new(NeverAbortWaker)
        }
    }
    for (durable, enabled, canceled, unavailable) in [
        (true, true, true, false),
        (true, true, false, true),
        (true, false, false, false),
        (false, true, false, false),
    ] {
        let server = spawn_loopback_server(LoopbackResponseMode::CompactExactSuccess);
        let config = ResolvedConfig {
            native_compaction: true,
            inner: native_compact_test_config(server.base_url()),
        };
        let runtime = CodexRuntime::new(Arc::new(crate::test_network_policy()));
        runtime.initialize_cache_diagnostics(BTreeMap::from([(
            config.inner.profile_namespace.clone(),
            if enabled {
                CacheDiagnostics::Metadata
            } else {
                CacheDiagnostics::Off
            },
        )]));
        if unavailable {
            runtime.mark_compact_route_unavailable(config.inference_identity());
        }
        let session = tau_proto::SessionId::parse("compact-policy-session").expect("session");
        let agent = tau_proto::AgentId::parse("compact-policy-agent").expect("agent");
        let context = compact_trigger_context();
        let mut request = test_prompt_payload(&session, &agent, &context);
        request.debug_provider_requests = durable;
        let (outcome, rows) = cache_capture_tests::capture(|| {
            runtime.compact(
                "compact-policy-prompt",
                &config,
                &request,
                &mut FixedAbort { canceled },
            )
        });
        if !durable || !enabled {
            assert!(rows.is_empty());
            assert!(matches!(outcome, CompactOutcome::Finished { .. }));
        } else {
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["dispatch_count"], 0);
            assert_eq!(
                rows[0]["outcome"],
                if canceled {
                    "canceled"
                } else {
                    "pre_dispatch_failure"
                }
            );
            assert_eq!(
                server
                    .counts()
                    .ws_upgrade_requests
                    .load(path_std_sync_atomic::Ordering::SeqCst),
                0
            );
        }
    }
}

/// Metadata opt-out is startup-frozen and never disables existing exact capture
/// correlation; ephemeral requests have neither metadata nor new persisted IDs.
#[test]
fn cache_diagnostic_policy_is_frozen_and_respects_durability() {
    for (durable, enabled) in [(true, false), (false, true)] {
        let server = spawn_loopback_server(LoopbackResponseMode::OrdinarySuccess);
        let config = ResolvedConfig {
            native_compaction: true,
            inner: test_config(server.base_url()),
        };
        let runtime = CodexRuntime::new(Arc::new(crate::test_network_policy()));
        let policy = if enabled {
            CacheDiagnostics::Metadata
        } else {
            CacheDiagnostics::Off
        };
        runtime.initialize_cache_diagnostics(BTreeMap::from([(
            config.inner.profile_namespace.clone(),
            policy,
        )]));
        runtime.initialize_cache_diagnostics(BTreeMap::new());
        let session = tau_proto::SessionId::parse("policy-session").expect("session identity");
        let agent = tau_proto::AgentId::parse("policy-agent").expect("agent identity");
        let context = tau_proto::PromptContext::default();
        let mut request = test_prompt_payload(&session, &agent, &context);
        request.debug_provider_requests = durable;
        let (outcome, rows) = cache_capture_tests::capture(|| {
            runtime.run_attempt(
                "policy-prompt",
                &config,
                &request,
                &mut NeverAbort,
                &mut |_| {},
            )
        });
        assert!(rows.is_empty());
        let AttemptOutcome::Finished(result) = outcome else {
            panic!("ordinary success")
        };
        assert_eq!(result.debug_capture.attempt_id.is_some(), durable);
        assert_eq!(
            server
                .counts()
                .ws_upgrade_requests
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
    }
}

/// Cancellation before connection setup emits one normal attempt exit with zero
/// actual dispatches, not an imagined request at the pool preparation boundary.
#[test]
fn cache_diagnostics_pre_dispatch_cancel_is_zero() {
    let config = ResolvedConfig {
        native_compaction: true,
        inner: test_config("http://unused.invalid".to_owned()),
    };
    let runtime = CodexRuntime::new(Arc::new(crate::test_network_policy()));
    let session = tau_proto::SessionId::parse("cancel-session").expect("session identity");
    let agent = tau_proto::AgentId::parse("cancel-agent").expect("agent identity");
    let context = tau_proto::PromptContext::default();
    let mut request = test_prompt_payload(&session, &agent, &context);
    request.debug_provider_requests = true;
    /// Local cancellation authority that prevents all provider egress.
    struct Canceled;
    impl TurnAbort for Canceled {
        fn is_aborted(&mut self) -> bool {
            true
        }
        fn register_waker(
            &mut self,
            _: Arc<dyn Fn() + Send + Sync + 'static>,
        ) -> Box<dyn TurnAbortWaker> {
            Box::new(NeverAbortWaker)
        }
    }
    let (_, rows) = cache_capture_tests::capture(|| {
        runtime.run_attempt(
            "cancel-prompt",
            &config,
            &request,
            &mut Canceled,
            &mut |_| {},
        )
    });
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["outcome"], "canceled");
    assert_eq!(rows[0]["dispatch_count"], 0);
    assert!(rows[0]["successful_dispatch_index"].is_null());
}

/// Sol/Terra 6.1 must retain coding tools without claiming unverified phase
/// support.
#[test]
fn gpt_6_1_models_publish_conservative_private_capabilities() {
    for model_id in ["gpt-6.1-sol", "gpt-6.1-terra"] {
        let models = models_for_provider(&ProviderName::new("chatgpt"));
        let model = models
            .iter()
            .find(|model| model.id.model.as_str() == model_id)
            .expect("GPT-6.1 model");
        assert_eq!(model.context_window.get(), 1_050_000);
        assert_eq!(
            model.max_input_tokens.map(|tokens| tokens.get()),
            Some(997_500)
        );
        assert_eq!(
            model.max_output_tokens.map(|tokens| tokens.get()),
            Some(128_000)
        );
        for level in [
            NativeReasoningEffort::Low,
            NativeReasoningEffort::Medium,
            NativeReasoningEffort::High,
            NativeReasoningEffort::XHigh,
            NativeReasoningEffort::Max,
        ] {
            assert!(model.efforts.contains(level));
        }
        assert!(!model.efforts.contains(NativeReasoningEffort::None));
        assert!(!model.efforts.contains(NativeReasoningEffort::Minimal));
        assert_eq!(
            model.supported_tool_types,
            vec![tau_proto::ToolType::Function, tau_proto::ToolType::Custom]
        );
        assert!(model.supports_parallel_tool_calls);
        assert!(model.supports_standalone_compaction);
        assert!(!model.supports_compaction);
        assert!(model.standalone_compaction_threshold.is_some());
        assert_eq!(
            model.input_modalities,
            vec![
                tau_proto::InputModality::Text,
                tau_proto::InputModality::Image
            ]
        );
        assert_eq!(
            model.tool_result_modalities,
            vec![
                tau_proto::InputModality::Text,
                tau_proto::InputModality::Image
            ]
        );
        for mode in [CodexMode::Standard, CodexMode::LiteCompatibility] {
            let config = config_for_model_mode(&model.id.model, "token".into(), None, mode);
            assert_eq!(config.mode, mode);
            assert!(!config.supports_verbosity);
            assert!(!config.supports_compaction);
        }
    }
}

/// Released GPT-6.2 and GPT-6.3 models must expose verified budgets, legal
/// effort levels and prices without changing defaults or inheriting unaudited
/// private capabilities.
#[test]
fn released_gpt_6_2_and_6_3_catalog_preserves_defaults_and_private_boundaries() {
    for provider in ["chatgpt", "work-chatgpt"] {
        for mode in [CodexMode::Standard, CodexMode::LiteCompatibility] {
            for (id, raw, input, output, prices) in [
                (
                    "gpt-6.2-astra",
                    1_050_000,
                    922_000,
                    Some(128_000),
                    (8_000_000, 400_000, 10_000_000, 40_000_000),
                ),
                (
                    "gpt-6.2-sol",
                    1_050_000,
                    922_000,
                    Some(128_000),
                    (2_000_000, 100_000, 2_500_000, 10_000_000),
                ),
                (
                    "gpt-6.3-astra",
                    872_000,
                    828_400,
                    None,
                    (8_000_000, 400_000, 10_000_000, 40_000_000),
                ),
            ] {
                let models = models_for_provider_mode(&ProviderName::new(provider), mode);
                let model = models
                    .iter()
                    .find(|model| model.id.model.as_str() == id)
                    .unwrap_or_else(|| panic!("missing released model {provider}/{id}"));
                assert_eq!(model.default_affinity, 0);
                assert_eq!(
                    models
                        .iter()
                        .max_by_key(|model| model.default_affinity)
                        .expect("default model")
                        .id
                        .model
                        .as_str(),
                    "gpt-6.1-sol"
                );
                assert_eq!(model.context_window.get(), raw);
                assert_eq!(
                    model.max_input_tokens.map(|tokens| tokens.get()),
                    Some(input)
                );
                assert_eq!(model.max_output_tokens.map(|tokens| tokens.get()), output);
                assert_eq!(
                    model.efforts,
                    tau_proto::ReasoningEffortCapability::mapped([
                        NativeReasoningEffort::Low,
                        NativeReasoningEffort::Medium,
                        NativeReasoningEffort::High,
                        NativeReasoningEffort::XHigh,
                        NativeReasoningEffort::Max,
                    ])
                );
                assert_eq!(
                    model.input_modalities,
                    vec![
                        tau_proto::InputModality::Text,
                        tau_proto::InputModality::Image
                    ]
                );
                assert_eq!(model.tool_result_modalities, model.input_modalities);
                assert_eq!(
                    model.supported_tool_types,
                    vec![tau_proto::ToolType::Function, tau_proto::ToolType::Custom]
                );
                assert_eq!(
                    model.supports_parallel_tool_calls,
                    !mode.is_lite_compatibility()
                );
                assert!(!model.supports_compaction);
                assert!(model.supports_standalone_compaction);
                assert!(model.standalone_compaction_threshold.is_some());
                let rates = model.estimated_api_cost_rates();
                assert_eq!(rates.uncached_input.as_micro_usd(), prices.0);
                assert_eq!(rates.cached_input.as_micro_usd(), prices.1);
                assert_eq!(
                    rates.cache_write_input.expect("write price").as_micro_usd(),
                    prices.2
                );
                assert_eq!(rates.output.as_micro_usd(), prices.3);
                assert!(model.est_cache_storage_cost_1m_token_hour_usd.is_none());
                let config = config_for_model_mode(&model.id.model, "token".into(), None, mode);
                assert_eq!(config.mode, mode);
                assert!(config.supports_reasoning_effort);
                assert!(config.supports_reasoning_summary);
                assert!(!config.supports_verbosity);
                assert!(!config.supports_compaction);
            }
        }
    }
}

/// Implicit defaults prefer only Sol 6.1 across namespaces and modes, while
/// explicit older-Sol selections remain available and retain their exact model.
#[test]
fn sol_default_promotion_preserves_explicit_older_model() {
    for provider in ["chatgpt", "work-chatgpt"] {
        for mode in [CodexMode::Standard, CodexMode::LiteCompatibility] {
            let models = models_for_provider_mode(&ProviderName::new(provider), mode);
            let preferred = models
                .iter()
                .find(|model| model.id.model.as_str() == "gpt-6.1-sol")
                .expect("Sol 6.1 remains published");
            assert_eq!(preferred.default_affinity, 900);
            for model in &models {
                assert_eq!(model.id.provider.as_str(), provider);
                if model.id != preferred.id {
                    assert!(model.default_affinity < preferred.default_affinity);
                }
            }
            let older = models
                .iter()
                .find(|model| model.id.model.as_str() == "gpt-6-sol")
                .expect("older Sol remains published");
            assert_eq!(older.default_affinity, 850);
            let config = config_for_model_mode(&older.id.model, "token".into(), None, mode);
            assert_eq!(config.model_id, "gpt-6-sol");
        }
    }
}

/// Ensures the provider publishes the complete hardcoded ChatGPT model list
/// with model-specific capabilities and effective context limits.
#[test]
fn publishes_chatgpt_model_metadata() {
    // ChatGPT account profiles do not store models; this crate is the
    // source of truth for their published model IDs and capabilities.
    let models = models_for_provider(&ProviderName::new("work-chatgpt"));
    let ids = models
        .iter()
        .map(|model| model.id.to_string())
        .collect::<Vec<_>>();

    assert_eq!(
        ids,
        vec![
            "work-chatgpt/gpt-6-sol",
            "work-chatgpt/gpt-6.1-sol",
            "work-chatgpt/gpt-6.1-terra",
            "work-chatgpt/gpt-6-luna",
            "work-chatgpt/gpt-5.6-sol",
            "work-chatgpt/gpt-5.6-terra",
            "work-chatgpt/gpt-5.6-luna",
            "work-chatgpt/gpt-6-astra",
            "work-chatgpt/gpt-6.2-astra",
            "work-chatgpt/gpt-6.2-sol",
            "work-chatgpt/gpt-6.3-astra",
            "work-chatgpt/gpt-5.3-codex",
        ],
    );
    let astra = models
        .iter()
        .find(|model| model.id.model.as_str() == "gpt-6-astra")
        .expect("gpt-6-astra model");
    assert_eq!(astra.default_affinity, 0);
    assert_eq!(
        astra.efforts.select(tau_proto::ReasoningIntent::Intensity(
            tau_proto::ReasoningIntensity::from_millionths(650_000)
        )),
        tau_proto::EffectiveReasoningEffort::Native(NativeReasoningEffort::Medium)
    );
    assert_eq!(
        astra.efforts.select(tau_proto::ReasoningIntent::Intensity(
            tau_proto::ReasoningIntensity::from_millionths(650_001)
        )),
        tau_proto::EffectiveReasoningEffort::Native(NativeReasoningEffort::High)
    );
    for level in [
        NativeReasoningEffort::Low,
        NativeReasoningEffort::Medium,
        NativeReasoningEffort::High,
        NativeReasoningEffort::XHigh,
        NativeReasoningEffort::Max,
    ] {
        assert!(astra.efforts.contains(level), "{level}");
    }
    assert!(!astra.efforts.contains(NativeReasoningEffort::None));
    assert!(!astra.efforts.contains(NativeReasoningEffort::Minimal));
    assert_eq!(
        models
            .iter()
            .max_by_key(|model| model.default_affinity)
            .expect("published model")
            .id
            .model
            .as_str(),
        "gpt-6.1-sol"
    );
    for model_id in ["gpt-6-sol", "gpt-6-luna"] {
        let model = models
            .iter()
            .find(|model| model.id.model.as_str() == model_id)
            .expect("GPT-6 Sol/Luna model");
        assert_eq!(model.context_window, CONTEMPORARY_RAW_CONTEXT_WINDOW);
        assert_eq!(
            model.max_input_tokens,
            Some(effective_context_window_for_model(model_id))
        );
        assert_eq!(
            model.max_output_tokens,
            Some(GPT_6_SOL_LUNA_MAX_OUTPUT_TOKENS)
        );
        for level in [
            NativeReasoningEffort::None,
            NativeReasoningEffort::Low,
            NativeReasoningEffort::Medium,
            NativeReasoningEffort::High,
            NativeReasoningEffort::XHigh,
            NativeReasoningEffort::Max,
        ] {
            assert!(model.efforts.contains(level), "{model_id}: {level}");
        }
        assert!(!model.efforts.contains(NativeReasoningEffort::Minimal));
        assert!(!model.supports_compaction);
        assert!(model.supports_standalone_compaction);
        assert!(model.standalone_compaction_threshold.is_some());
    }
    assert!(
        models
            .iter()
            .filter(|model| model.id.model.as_str().starts_with("gpt-5.6-"))
            .all(|model| !model.supports_compaction)
    );
    assert!(
        models
            .iter()
            .filter(|model| model.id.model.as_str().starts_with("gpt-5.6-"))
            .all(|model| {
                model.supports_standalone_compaction
                    && model.standalone_compaction_threshold
                        == Some(tau_proto::TokenCount::new(945_000))
            })
    );
    assert!(
        models
            .iter()
            .filter(|model| {
                !model.id.model.as_str().starts_with("gpt-5.6-")
                    && model.id.model.as_str() != "gpt-6-astra"
                    && model.id.model.as_str() != "gpt-6.2-astra"
                    && model.id.model.as_str() != "gpt-6.2-sol"
                    && model.id.model.as_str() != "gpt-6.3-astra"
                    && !is_gpt_6_workhorse(model.id.model.as_str())
            })
            .all(|model| model.supports_compaction)
    );
    assert!(
        models
            .iter()
            .all(|model| model.tags.iter().any(|tag| tag.as_str() == "shell:chatgpt"))
    );
    assert!(
        models
            .iter()
            .all(|model| model.tags.iter().any(|tag| tag.as_str() == "backend:codex"))
    );
    assert!(models.iter().all(|model| {
        model
            .tags
            .iter()
            .any(|tag| tag.as_str() == "tools:custom-text")
    }));
    assert_eq!(
        models
            .iter()
            .find(|model| model.id.model.as_str() == "gpt-5.6-sol")
            .expect("gpt-5.6-sol model")
            .context_window,
        CONTEMPORARY_RAW_CONTEXT_WINDOW
    );
    assert_eq!(
        models
            .iter()
            .find(|model| model.id.model.as_str() == "gpt-5.6-sol")
            .expect("gpt-5.6-sol model")
            .max_input_tokens,
        Some(effective_context_window_for_model("gpt-5.6-sol"))
    );
    assert!(
        models
            .iter()
            .filter(|model| model.id.model.as_str().starts_with("gpt-5.6-"))
            .all(|model| model.efforts.contains(NativeReasoningEffort::Max))
    );
    assert!(
        models
            .iter()
            .filter(|model| {
                !model.id.model.as_str().starts_with("gpt-5.6-")
                    && model.id.model.as_str() != "gpt-6-astra"
                    && !is_gpt_6_2(model.id.model.as_str())
                    && model.id.model.as_str() != "gpt-6.3-astra"
                    && !is_gpt_6_workhorse(model.id.model.as_str())
            })
            .all(|model| !model.efforts.contains(NativeReasoningEffort::Max))
    );
    assert!(models.iter().all(|model| {
        model
            .input_modalities
            .contains(&tau_proto::InputModality::Image)
            && model
                .tool_result_modalities
                .contains(&tau_proto::InputModality::Image)
    }));
}

/// Retirement changes discovery only: saved historical models still resolve
/// with their original capabilities in both startup-selected modes.
#[test]
fn retired_chatgpt_models_remain_explicitly_configurable() {
    let provider = ProviderName::new("chatgpt");
    for mode in [CodexMode::Standard, CodexMode::LiteCompatibility] {
        let published = models_for_provider_mode(&provider, mode);
        for name in ["gpt-5.5", "gpt-5.4", "gpt-5.4-mini"] {
            assert!(
                !published
                    .iter()
                    .any(|model| model.id.model.as_str() == name)
            );
            let config =
                config_for_model_mode(&ModelName::new(name), "token".to_owned(), None, mode);
            assert_eq!(config.model_id, name);
            assert_eq!(config.mode, CodexMode::Standard);
            assert!(config.supports_compaction);
        }
    }
}

/// Publication must agree with the source-audited image wire contract for every
/// catalog entry and account namespace, including the Zulip bot's Luna route.
/// Unknown names must not inherit image disclosure from a familiar prefix.
#[test]
fn image_modalities_follow_exact_audited_routes() {
    for provider in ["chatgpt", "chatgpt-fedi"] {
        for mode in [CodexMode::Standard, CodexMode::LiteCompatibility] {
            let provider = ProviderName::new(provider);
            for model in CHATGPT_MODELS {
                let info = model_info(&provider, model, mode);
                assert!(supports_image_tool_results(model), "{model}");
                assert_eq!(
                    info.tags
                        .iter()
                        .any(|tag| tag.as_str() == tau_proto::AUDIO_RESULTS_TAG),
                    *model == "gpt-6.3-astra"
                );
                assert_eq!(info.id.provider, provider);
                assert_eq!(
                    info.input_modalities,
                    vec![
                        tau_proto::InputModality::Text,
                        tau_proto::InputModality::Image
                    ],
                    "{model}"
                );
                assert_eq!(
                    info.tool_result_modalities, info.input_modalities,
                    "{model}"
                );
            }
            for model in [
                "gpt-6.3-astra-experimental",
                "gpt-6.2-astra-experimental",
                "gpt-6.2-sol-experimental",
                "gpt-6-luna-experimental",
                "gpt-6.1-sol-experimental",
                "gpt-5.6-experimental",
                "gpt-6",
                "text-only",
            ] {
                let info = model_info(&provider, model, mode);
                assert!(!supports_image_tool_results(model), "{model}");
                assert_eq!(info.input_modalities, vec![tau_proto::InputModality::Text]);
                assert_eq!(info.tool_result_modalities, info.input_modalities);
            }
        }
    }
}

#[test]
fn config_for_model_enables_codex_responses_capabilities() {
    // The builtin registry only supplies account credentials; ChatGPT owns
    // the Responses feature matrix for its model IDs.
    let config = config_for_model(
        &ModelName::new("gpt-5.3-codex"),
        "token".to_owned(),
        Some("account".to_owned()),
    );

    assert_eq!(config.base_url, DEFAULT_BASE_URL);
    assert_eq!(config.api_key, "token");
    assert_eq!(config.account_id.as_deref(), Some("account"));
    assert!(config.supports_compaction);
    assert!(config.supports_encrypted_reasoning);
}

/// A configured non-default provider namespace must reach the private wire
/// configuration as the same validated identity, rather than a raw or default
/// profile string.
#[test]
fn resolved_provider_config_retains_typed_profile_namespace() {
    let provider = ProviderName::new("work-chatgpt");
    let config = resolved_config_for_provider_model(
        &provider,
        &ModelName::new("gpt-5.3-codex"),
        ResolvedCredentials::new("token".to_owned(), Some("account".to_owned())),
        CodexMode::Standard,
    );

    assert_eq!(config.inner.profile_namespace, provider);
}

/// Exact audited model IDs, rather than a name prefix, control GPT-5.6 image
/// and standalone-compaction capabilities.
#[test]
fn unaudited_gpt_5_6_suffix_does_not_gain_audited_route_capabilities() {
    let model = "gpt-5.6-experimental";
    let info = model_info(
        &ProviderName::new("chatgpt"),
        model,
        responses::ResponsesMode::Standard,
    );
    let config = config_for_model(&ModelName::new(model), "token".to_owned(), None);

    assert!(
        !info
            .input_modalities
            .contains(&tau_proto::InputModality::Image)
    );
    assert!(
        !info
            .tool_result_modalities
            .contains(&tau_proto::InputModality::Image)
    );
    assert!(config.supports_compaction);
}

/// Keeps published input budgets, native compaction thresholds, and request
/// configuration aligned for every contemporary model, namespace, and mode.
/// Exact-ID fallback cases prevent accidentally enlarging legacy or unknown
/// models.
#[test]
fn context_defaults_align_metadata_and_request_configuration() {
    for provider in ["chatgpt", "work-chatgpt"] {
        for mode in [CodexMode::Standard, CodexMode::LiteCompatibility] {
            for (model, raw, effective) in [
                ("gpt-5.6-sol", 1_050_000, 997_500),
                ("gpt-5.6-terra", 1_050_000, 997_500),
                ("gpt-5.6-luna", 1_050_000, 997_500),
                ("gpt-6-astra", 1_050_000, 997_500),
                ("gpt-6.2-astra", 1_050_000, 922_000),
                ("gpt-6.2-sol", 1_050_000, 922_000),
                ("gpt-6.3-astra", 872_000, 828_400),
                ("gpt-6-sol", 1_050_000, 997_500),
                ("gpt-6-luna", 1_050_000, 997_500),
                ("gpt-6.1-sol", 1_050_000, 997_500),
                ("gpt-6.1-terra", 1_050_000, 997_500),
                ("gpt-5.5", 272_000, 258_400),
                ("gpt-5.4", 272_000, 258_400),
                ("gpt-5.4-mini", 272_000, 258_400),
                ("gpt-5.3-codex", 272_000, 258_400),
                ("gpt-5.6-experimental", 272_000, 258_400),
                ("gpt-6-astra-experimental", 272_000, 258_400),
                ("gpt-6.1-sol-experimental", 272_000, 258_400),
                ("gpt-6.1-terra-experimental", 272_000, 258_400),
                ("gpt-6.3-astra-experimental", 272_000, 258_400),
                ("gpt-6", 272_000, 258_400),
                ("unknown", 272_000, 258_400),
            ] {
                let provider = ProviderName::new(provider);
                let info = model_info(&provider, model, mode);
                let config = resolved_config_for_provider_model(
                    &provider,
                    &ModelName::new(model),
                    ResolvedCredentials::new("token".to_owned(), None),
                    mode,
                );
                assert_eq!(info.context_window.get(), raw, "{provider}/{model}");
                assert_eq!(
                    info.max_input_tokens.map(|tokens| tokens.get()),
                    Some(effective),
                    "{provider}/{model}"
                );
                assert_eq!(
                    info.standalone_compaction_threshold
                        .map(|tokens| tokens.get()),
                    Some((raw * 90 / 100).min(effective)),
                    "{provider}/{model}"
                );
                assert_eq!(config.raw_context_window().get(), raw, "{provider}/{model}");
            }
        }
    }
}

/// Ensures audited GPT-5.6 and GPT-6 models omit provider-inline compaction
/// while older models retain it.
#[test]
fn config_scopes_inline_compaction_away_from_newer_models() {
    let gpt_6 = config_for_model(&ModelName::new("gpt-6-sol"), "token".to_owned(), None);
    let gpt_5_6 = config_for_model(&ModelName::new("gpt-5.6-terra"), "token".to_owned(), None);
    let gpt_5_5 = config_for_model(&ModelName::new("gpt-5.5"), "token".to_owned(), None);

    assert!(!gpt_6.supports_compaction);
    assert!(!gpt_5_6.supports_compaction);
    assert!(gpt_5_5.supports_compaction);
}

/// Astra must reach scheduled and explicit native compaction through every
/// namespace in both Responses modes.
#[test]
fn astra_aliases_publish_native_standalone_compaction_without_surface_changes() {
    for provider in ["chatgpt", "work-chatgpt"] {
        for requested_mode in [CodexMode::Standard, CodexMode::LiteCompatibility] {
            let provider = ProviderName::new(provider);
            let models = models_for_provider_mode(&provider, requested_mode);
            let astra = models
                .iter()
                .find(|model| model.id.model.as_str() == "gpt-6-astra")
                .expect("Astra model");
            assert_eq!(astra.id.provider, provider);
            assert!(!astra.supports_compaction);
            assert!(astra.supports_standalone_compaction);
            assert!(!astra.standalone_compaction_generation_negative);
            assert_eq!(
                astra.standalone_compaction_threshold,
                Some(tau_proto::TokenCount::new(945_000))
            );
            assert_eq!(astra.context_window, tau_proto::TokenCount::new(1_050_000));
            assert_eq!(
                astra.max_input_tokens,
                Some(tau_proto::TokenCount::new(997_500))
            );
            assert_eq!(
                astra.supports_parallel_tool_calls,
                !requested_mode.is_lite_compatibility()
            );
            assert_eq!(
                astra.input_modalities,
                vec![
                    tau_proto::InputModality::Text,
                    tau_proto::InputModality::Image
                ]
            );
            assert_eq!(
                astra.tool_result_modalities,
                vec![
                    tau_proto::InputModality::Text,
                    tau_proto::InputModality::Image
                ]
            );
            let config = resolved_config_for_provider_model(
                &provider,
                &astra.id.model,
                ResolvedCredentials::new("token".to_owned(), None),
                requested_mode,
            );
            assert_eq!(config.inner.mode, requested_mode);
            assert!(!config.inner.supports_compaction);
            assert_eq!(config.inner.model_id, "gpt-6-astra");
        }
    }
}

/// The advertised serial-call catalog and resolved wire mode agree on the
/// exact models opted into Lite, without expanding to near-match IDs.
#[test]
fn lite_compatibility_is_scoped_to_audited_models() {
    let mode = CodexMode::LiteCompatibility;
    let models = models_for_provider_mode(&ProviderName::new("chatgpt"), mode);
    let expected = [
        "gpt-6-sol",
        "gpt-6.1-sol",
        "gpt-6.1-terra",
        "gpt-6-luna",
        "gpt-5.6-sol",
        "gpt-5.6-terra",
        "gpt-5.6-luna",
        "gpt-6-astra",
        "gpt-6.2-astra",
        "gpt-6.2-sol",
        "gpt-6.3-astra",
    ];
    for model in &models {
        let lite = expected.contains(&model.id.model.as_str());
        assert_eq!(model.supports_parallel_tool_calls, !lite, "{}", model.id);
        assert_eq!(
            model.hosted_tool_capabilities.is_empty(),
            lite,
            "{}",
            model.id
        );
        let config = config_for_model_mode(&model.id.model, "token".into(), None, mode);
        assert_eq!(config.mode.is_lite_compatibility(), lite, "{}", model.id);
    }
    for name in expected {
        assert!(
            models.iter().any(|model| model.id.model.as_str() == name),
            "{name}"
        );
    }
    for older_or_unknown in [
        "gpt-5.5",
        "gpt-5.6-sol-preview",
        "gpt-6.2-astra-preview",
        "gpt-6",
    ] {
        let config = config_for_model_mode(
            &ModelName::new(older_or_unknown),
            "token".into(),
            None,
            mode,
        );
        assert_eq!(config.mode, CodexMode::Standard, "{older_or_unknown}");
    }
}

/// A size close must stop at the backend terminal boundary for ordinary,
/// native compact, and local-summary requests, including on the repair socket
/// and after semantic output. No threshold or token-overflow authority follows.
#[test]
fn websocket_message_size_close_never_redispatches_or_retries() {
    for operation in 0..3 {
        for repair in [false, true] {
            // Local summaries already prohibit transparent socket repair.
            if operation == 2 && repair {
                continue;
            }
            for semantic in [false, true] {
                let server = spawn_loopback_server(LoopbackResponseMode::MessageSizeClose {
                    repair,
                    semantic,
                    native: operation == 1,
                });
                let config = ResolvedConfig {
                    native_compaction: operation != 2,
                    inner: if operation == 1 {
                        native_compact_test_config(server.base_url())
                    } else {
                        test_config(server.base_url())
                    },
                };
                let runtime = CodexRuntime::new(Arc::new(crate::test_network_policy()));
                let session = tau_proto::SessionId::parse("size-close").expect("session");
                let agent = tau_proto::AgentId::parse("size-close").expect("agent");
                let context = if operation == 0 {
                    tau_proto::PromptContext::default()
                } else {
                    compact_trigger_context()
                };
                let request = test_prompt_payload(&session, &agent, &context);
                let error = if operation == 0 {
                    let AttemptOutcome::Terminal {
                        error,
                        progress,
                        backend_reached: true,
                    } = runtime.run_attempt(
                        "ap-size-close",
                        &config,
                        &request,
                        &mut NeverAbort,
                        &mut |_| {},
                    )
                    else {
                        panic!("size close must terminalize ordinary inference");
                    };
                    assert_eq!(progress == SemanticProgress::None, !semantic);
                    error
                } else {
                    let CompactOutcome::Terminal {
                        error,
                        backend_reached: true,
                    } = runtime.compact("ap-size-close", &config, &request, &mut NeverAbort)
                    else {
                        panic!(
                            "size close must terminalize compaction: operation={operation}, repair={repair}, semantic={semantic}"
                        );
                    };
                    error
                };
                assert_eq!(error.retry_decision(), None);
                assert_eq!(
                    error.failure_kind(),
                    Some(if operation != 0 && semantic {
                        tau_proto::ProviderFailureKind::Unknown
                    } else {
                        tau_proto::ProviderFailureKind::WebSocketMessageTooLarge
                    })
                );
                if operation != 0 && semantic {
                    assert!(
                        !error
                            .failure_kind()
                            .is_some_and(tau_proto::ProviderFailureKind::is_capacity_rejection)
                    );
                } else {
                    assert_eq!(
                        error.to_string(),
                        "provider WebSocket closed with code 1009 (message too big); unchanged request will not be retried"
                    );
                }
                let expected = if repair { 2 } else { 1 };
                assert_eq!(
                    server.counts.requests.lock().expect("requests").len(),
                    expected
                );
                assert_eq!(
                    server
                        .counts
                        .ws_upgrade_requests
                        .load(path_std_sync_atomic::Ordering::SeqCst),
                    expected
                );
                assert_eq!(
                    server
                        .counts
                        .http_post_requests
                        .load(path_std_sync_atomic::Ordering::SeqCst),
                    0
                );
            }
        }
    }
}

/// Fresh oversized inference, native compact, and local-summary requests stop
/// before dispatch with no backend attribution or invented accounting.
#[test]
fn local_preflight_rejection_has_no_dispatch_or_usage() {
    let oversized = "x".repeat(16_000_000);
    for operation in 0..3 {
        let server = spawn_loopback_server(LoopbackResponseMode::CompactExactSuccess);
        let config = ResolvedConfig {
            native_compaction: operation != 2,
            inner: if operation == 1 {
                native_compact_test_config(server.base_url())
            } else {
                test_config(server.base_url())
            },
        };
        let runtime = CodexRuntime::new(Arc::new(crate::test_network_policy()));
        let session = tau_proto::SessionId::parse("local-size").expect("session");
        let agent = tau_proto::AgentId::parse("local-size").expect("agent");
        let context = compact_trigger_context();
        let mut request = test_prompt_payload(&session, &agent, &context);
        request.system_prompt = &oversized;
        let error = if operation == 0 {
            let AttemptOutcome::Terminal {
                error,
                progress,
                backend_reached,
            } = runtime.run_attempt(
                "local-size",
                &config,
                &request,
                &mut NeverAbort,
                &mut |_| {},
            )
            else {
                panic!("local inference rejection");
            };
            assert!(!backend_reached);
            assert_eq!(progress, SemanticProgress::None);
            error
        } else {
            let CompactOutcome::Terminal {
                error,
                backend_reached,
            } = runtime.compact("local-size", &config, &request, &mut NeverAbort)
            else {
                panic!("local compact rejection");
            };
            assert!(!backend_reached);
            error
        };
        assert_eq!(
            error.failure_kind(),
            Some(tau_proto::ProviderFailureKind::EncodedMessageTooLarge)
        );
        assert!(error.response_accounting().is_none());
        assert!(error.retry_decision().is_none());
        assert!(server.counts.requests.lock().expect("requests").is_empty());
    }
}

/// A streaming request rejection must leave the finite attempt as a typed
/// terminal error, never a scheduled retry or transparent socket repair.
#[test]
fn websocket_request_error_terminalizes_after_one_dispatch() {
    for code in [
        "cyber_policy",
        "invalid_prompt",
        "bio_policy",
        "model_not_found",
    ] {
        let server = spawn_loopback_server(LoopbackResponseMode::DirectProviderError(code));
        let config = ResolvedConfig {
            native_compaction: true,
            inner: test_config(server.base_url()),
        };
        let runtime = CodexRuntime::new(Arc::new(crate::test_network_policy()));
        let session_id = tau_proto::SessionId::parse("session-policy-error").expect("session");
        let agent_id = tau_proto::AgentId::parse("agent-policy-error").expect("agent");
        let context = tau_proto::PromptContext::default();
        let request = test_prompt_payload(&session_id, &agent_id, &context);
        let outcome = runtime.run_attempt(
            "ap-policy-error",
            &config,
            &request,
            &mut NeverAbort,
            &mut |_| {},
        );
        let AttemptOutcome::Terminal {
            error,
            progress,
            backend_reached,
        } = outcome
        else {
            panic!("{code} must terminalize the attempt");
        };
        assert!(backend_reached);
        assert_eq!(progress, SemanticProgress::None);
        assert_eq!(error.retry_decision(), None);
        assert_eq!(
            error.failure_kind(),
            Some(tau_proto::ProviderFailureKind::RequestRejected)
        );
        assert_eq!(
            error.to_string(),
            format!("provider rejected the request ({code})")
        );
        assert_eq!(
            server
                .counts()
                .ws_upgrade_requests
                .load(path_std_sync_atomic::Ordering::SeqCst),
            1
        );
        assert_eq!(
            server
                .counts()
                .http_post_requests
                .load(path_std_sync_atomic::Ordering::SeqCst),
            0
        );
    }
}

/// Structured capacity/throttle errors must reach the scheduler with validated
/// nested retry advice, without spending a transparent socket repair or
/// exposing private provider prose.
#[test]
fn websocket_retry_advice_reaches_scheduler_after_one_dispatch() {
    use tau_provider::retry_policy::RetryClass;

    for (code, expected_class) in [
        ("policy_capacity_unavailable", RetryClass::Overload),
        ("rate_limit_exceeded", RetryClass::Throttle),
    ] {
        let server = spawn_loopback_server(LoopbackResponseMode::DirectProviderError(code));
        let config = ResolvedConfig {
            native_compaction: true,
            inner: test_config(server.base_url()),
        };
        let runtime = CodexRuntime::new(Arc::new(crate::test_network_policy()));
        let session_id = tau_proto::SessionId::parse("session-retry-advice").expect("session");
        let agent_id = tau_proto::AgentId::parse("agent-retry-advice").expect("agent");
        let context = tau_proto::PromptContext::default();
        let request = test_prompt_payload(&session_id, &agent_id, &context);
        let outcome = runtime.run_attempt(
            "ap-retry-advice",
            &config,
            &request,
            &mut NeverAbort,
            &mut |_| {},
        );
        let AttemptOutcome::Retry {
            decision,
            progress,
            canonical_unauthorized,
            ..
        } = outcome
        else {
            panic!("{code} must reach the scheduler");
        };
        assert_eq!(decision.class, expected_class);
        assert_eq!(decision.retry_after, Some(Duration::from_secs(12)));
        assert_eq!(progress, SemanticProgress::None);
        assert!(!canonical_unauthorized);
        assert_eq!(
            server
                .counts()
                .ws_upgrade_requests
                .load(path_std_sync_atomic::Ordering::SeqCst),
            1
        );
        assert_eq!(
            server
                .counts()
                .http_post_requests
                .load(path_std_sync_atomic::Ordering::SeqCst),
            0
        );
    }
}

/// A generic terminal rejection must not infer a public reason from its private
/// detail, even when that detail contains a recognized policy-code lookalike.
#[test]
fn codex_generic_rejection_display_keeps_backend_detail_private() {
    let error = CodexError(common::LlmError::ProviderFailure(
        tau_proto::ProviderFailureKind::RequestRejected,
        "cyber_policy private backend detail canary".to_owned(),
    ));
    assert_eq!(
        error.to_string(),
        "provider rejected the request (RequestRejected)"
    );
}

/// A WebSocket capability rejection surfaces after one upgrade and never
/// retries the logical turn through HTTP/SSE.
#[test]
fn websocket_capability_error_does_not_fallback_to_http_sse() {
    let server = spawn_ws_426_server();
    let config = ResolvedConfig {
        native_compaction: true,
        inner: test_config(server.base_url()),
    };
    let runtime = CodexRuntime::new(Arc::new(crate::test_network_policy()));
    let session_id =
        tau_proto::SessionId::parse("session-ws-426").expect("known-safe SessionId must be valid");
    let agent_id = tau_proto::AgentId::parse("agent-ws-426").expect("agent id");
    let context = tau_proto::PromptContext::default();
    let request = test_prompt_payload(&session_id, &agent_id, &context);
    let mut abort = NeverAbort;
    let outcome = runtime.run_attempt("ap-ws-426", &config, &request, &mut abort, &mut |_| {});
    let AttemptOutcome::Terminal {
        error,
        progress,
        backend_reached,
    } = outcome
    else {
        panic!("WS 426 must be terminal");
    };
    assert!(!backend_reached);
    assert_eq!(progress, SemanticProgress::None);
    assert_eq!(
        error.failure_kind(),
        Some(tau_proto::ProviderFailureKind::RequestRejected)
    );
    assert_eq!(
        error.to_string(),
        "Codex requires WebSocket; Tau has no HTTP/SSE fallback"
    );
    assert_eq!(
        server
            .counts()
            .ws_upgrade_requests
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    assert_eq!(
        server
            .counts()
            .http_post_requests
            .load(std::sync::atomic::Ordering::SeqCst),
        0,
        "WS failure must not fall back to HTTP/SSE POST"
    );
}

/// Exhausting the per-turn WebSocket retry budget surfaces the transport
/// failure without disabling WebSocket or replaying over HTTP/SSE.
#[test]
fn retryable_websocket_exhaustion_does_not_fallback_to_http_sse() {
    let server = spawn_ws_disconnect_server();
    let config = test_config(server.base_url());
    let runtime = CodexRuntime::new(Arc::new(crate::test_network_policy()));
    let session_id = tau_proto::SessionId::parse("session-ws-retry")
        .expect("known-safe SessionId must be valid");
    let agent_id = tau_proto::AgentId::parse("agent-ws-retry").expect("agent id");
    let context = tau_proto::PromptContext::default();
    let request = test_prompt_payload(&session_id, &agent_id, &context);
    let mut abort = NeverAbort;
    let mut dispatched = 0;
    let outcome = runtime.run_attempt(
        "ap-ws-retry",
        &ResolvedConfig {
            native_compaction: true,
            inner: config,
        },
        &request,
        &mut abort,
        &mut |update| {
            if matches!(update, StreamUpdate::Dispatched(_)) {
                dispatched += 1;
            }
        },
    );
    let AttemptOutcome::Retry {
        decision, progress, ..
    } = outcome
    else {
        panic!("retryable WS failure should surface after budget exhaustion");
    };
    assert_eq!(
        decision.class,
        tau_provider::retry_policy::RetryClass::Transport
    );
    assert_eq!(progress, SemanticProgress::None);
    assert_eq!(
        dispatched, 0,
        "a socket that dies before request enqueue has no dispatch origin"
    );
    assert_eq!(
        server
            .counts()
            .ws_upgrade_requests
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "pre-dispatch connection failure returns to the outer scheduler"
    );
    assert_eq!(
        server
            .counts()
            .http_post_requests
            .load(std::sync::atomic::Ordering::SeqCst),
        0,
        "retry exhaustion must not fall back to HTTP/SSE POST"
    );
}

/// Semantic output followed by a dead socket must surface as parsed retry
/// without spending the internal replay budget.
#[test]
fn run_attempt_does_not_replay_after_semantic_progress() {
    let server = spawn_ws_semantic_close_server();
    let config = ResolvedConfig {
        native_compaction: true,
        inner: test_config(server.base_url()),
    };
    let runtime = CodexRuntime::new(Arc::new(crate::test_network_policy()));
    let session_id = tau_proto::SessionId::parse("session-semantic-close")
        .expect("known-safe SessionId must be valid");
    let agent_id = tau_proto::AgentId::parse("agent-semantic-close").expect("agent id");
    let context = tau_proto::PromptContext::default();
    let request = test_prompt_payload(&session_id, &agent_id, &context);
    let mut abort = NeverAbort;
    let mut dispatched = 0;
    let outcome = runtime.run_attempt(
        "ap-semantic-close",
        &config,
        &request,
        &mut abort,
        &mut |update| {
            if matches!(update, StreamUpdate::Dispatched(_)) {
                dispatched += 1;
            }
        },
    );
    let AttemptOutcome::Retry { progress, .. } = outcome else {
        panic!("semantic close must return scheduler-owned retry");
    };
    assert_eq!(progress, SemanticProgress::Parsed);
    assert_eq!(dispatched, 1);
    assert_eq!(
        server
            .counts()
            .ws_upgrade_requests
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "semantic output prohibits a replacement connection"
    );
}
