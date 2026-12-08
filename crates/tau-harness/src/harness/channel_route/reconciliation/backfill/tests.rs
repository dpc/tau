use super::*;

/// Reimporting an identical full journal at the census limit consumes no new
/// capacity. One genuinely new observation crosses the limit and closes it.
#[test]
fn full_census_reimports_without_spending_the_budget_twice() {
    let mut evidence = Evidence::default();
    let publisher = MessagePublisherId::parse("bridge").expect("publisher");
    let agent = AgentId::parse("owner").expect("agent");
    let session = "session".parse().expect("session");
    let creation = Some(ObservationId::random());
    let event = Event::MessageDelivered(tau_proto::MessageDelivered::new(
        publisher.clone(),
        tau_proto::MessageAgentTarget::new(agent.as_str()),
        MessageFactId::new("same"),
        tau_proto::MessageParty {
            stable_id: "sender".into(),
            display_name: None,
            sender_auth: None,
            sender_trust: None,
        },
        None,
        "body",
    ));
    let records: Vec<_> = (1..=KEYS + 1)
        .map(|i| tau_core::PersistedAgentEvent {
            seq: tau_core::PersistedAgentEventSeq::new(i as u64),
            observation_id: ObservationId::from_bytes((i as u128).to_be_bytes()),
            event: event.clone(),
            source: None,
            recorded_at: tau_proto::UnixMicros::new(0),
            trace_origin: None,
            fold_semantics: Default::default(),
            parent: tau_core::AgentEventParent::InheritHead,
        })
        .collect();
    for _ in 0..2 {
        evidence.observe_import(&session, &agent, creation, &records[..KEYS]);
        assert!(matches!(
            evidence.omitted_legacy[&publisher],
            HistoricalCut::Census(_)
        ));
    }
    evidence.observe_import(&session, &agent, creation, &records);
    assert!(matches!(
        evidence.omitted_legacy[&publisher],
        HistoricalCut::Partial
    ));
}
