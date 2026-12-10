//! Configured, network-free message bridge for the native route acceptance
//! test.

use std::fs::OpenOptions;
use std::io::{Write, stdin, stdout};
use std::os::unix::net::UnixDatagram;
use std::path::PathBuf;

use serde::Deserialize;
use serde_json::json;
use tau_client::{
    ChannelRouteClient, ClientError, ClientHandle, ClientResult, ExtensionBuilder, TauExtension,
    TauExtensionRunner,
};
use tau_proto::channel_route::{
    ChannelRouteOperation, ChannelRouteOutcome, NativeScope, OutboundDestination, OutboundInvoke,
    OutboundReceipt, OutboundRequest, RouteAction, RouteLifetime, RouteResource,
};
use tau_proto::{
    AgentId, Event, EventName, HarnessOutputMessage, ObservationId, ProtocolVersion, SessionId,
    ToolName, ToolSpec, ToolType,
};

const BACKING: &str = "fixture_native_send";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    /// Exact daemon session in this fixture.
    session: SessionId,
    /// Main with the ordinary native authority.
    main: AgentId,
    /// Fixture-private completion barrier for startup advertisements.
    ready: PathBuf,
    /// Fixture-private append-only log of native invocations and effects.
    trace: PathBuf,
}

#[derive(Default)]
struct State {
    /// Operational configuration and the negotiated protocol revision.
    config: Option<(Config, Option<ProtocolVersion>)>,
    /// RPCs whose private results are expected.
    pending: std::collections::BTreeMap<String, Pending>,
    /// The three offers are published once, after the seeded main is live.
    started: bool,
}

enum Pending {
    Advertise(Box<OutboundDestination>),
    Offer,
    Admit(Box<OutboundInvoke>),
    Finish,
}

struct NativeBridge;

impl TauExtension for NativeBridge {
    type State = State;

    fn name(&self) -> &'static str {
        "native-fixture"
    }

    fn register(self, builder: &mut ExtensionBuilder<State>) {
        builder
            .message_bridge()
            .subscribe([EventName::PROVIDER_RESPONSE_FINISHED])
            .tool(
                ToolSpec {
                    exec_signature: None,
                    name: ToolName::new(BACKING),
                    cancellable: false,
                    provider_scope: None,
                    model_visible_name: None,
                    description: Some("Fixture-only native message backing".into()),
                    tool_type: ToolType::Function,
                    parameters: Some(json!({"type":"object","additionalProperties":false})),
                    format: None,
                    tags: vec![],
                    enabled_by_default: false,
                    background_support: None,
                    examples: vec![],
                },
                |_| {
                    Err(ClientError::handler(
                        "unexpected direct native backing call",
                    ))
                },
            )
            .configure::<Config>(|cx| {
                *cx.state = State {
                    config: Some((cx.config, cx.configure.harness_protocol_version)),
                    ..State::default()
                };
                Ok(())
            })
            .on_output_message(State::receive);
    }
}

impl State {
    fn receive(
        message: &HarnessOutputMessage,
        state: &mut Self,
        handle: &ClientHandle,
    ) -> ClientResult<()> {
        let Some((config, _)) = &state.config else {
            return Ok(());
        };
        match message {
            HarnessOutputMessage::Deliver(delivery) if !state.started && !delivery.is_replay() => {
                if matches!(delivery.event(), Event::ProviderResponseFinished(done)
                    if done.agent_id == config.main)
                {
                    let main = config.main.clone();
                    state.started = true;
                    for (channel, requestable) in
                        [("incident", true), ("restricted", true), ("private", false)]
                    {
                        let resource = RouteResource {
                            locator: format!("native-fixture/#{channel}/thread")
                                .parse()
                                .map_err(ClientError::handler)?,
                            scope: NativeScope::new(
                                vec!["fixture-workspace".into()],
                                vec![format!("channel-{channel}"), "thread-1".into()],
                                RouteLifetime::Stable,
                            )
                            .map_err(ClientError::handler)?,
                            ordinary: main.clone(),
                        };
                        let destination = Box::new(OutboundDestination {
                            resource: resource.clone(),
                            key: ObservationId::random(),
                            requestable,
                            reply: None,
                            actions: vec![RouteAction {
                                name: "message".into(),
                                backing: ToolName::new(BACKING),
                                options: json!({"type":"object","additionalProperties":false}),
                                modes: vec![],
                                attachments_only: false,
                            }],
                        });
                        state.start(
                            handle,
                            ChannelRouteOperation::Advertise { resource },
                            Pending::Advertise(destination),
                        )?;
                    }
                }
            }
            HarnessOutputMessage::OutboundInvoke(invoke) => {
                state.record("invoke", invoke)?;
                state.outbound(
                    handle,
                    OutboundRequest::Admit {
                        attempt: invoke.attempt,
                    },
                    Pending::Admit(invoke.clone()),
                )?;
            }
            HarnessOutputMessage::ChannelRouteResult(result) => {
                match (state.pending.remove(&result.request_id), &result.outcome) {
                    (Some(Pending::Advertise(destination)), ChannelRouteOutcome::Updated) => state
                        .outbound(
                            handle,
                            OutboundRequest::Offer { destination },
                            Pending::Offer,
                        )?,
                    (Some(Pending::Offer), ChannelRouteOutcome::Offered { address, .. }) => {
                        state.record("offer", address)?;
                        if state.pending.is_empty() {
                            UnixDatagram::unbound()
                                .and_then(|socket| socket.send_to(b"ready", &config.ready))
                                .map_err(|error| ClientError::handler(error.to_string()))?;
                        }
                    }
                    (Some(Pending::Admit(invoke)), ChannelRouteOutcome::Updated) => {
                        // The only stand-in for an external native transport
                        // send.
                        state.record("send", &invoke)?;
                        state.outbound(
                            handle,
                            OutboundRequest::Finish {
                                attempt: invoke.attempt,
                                receipt: OutboundReceipt::Confirmed(json!({"fixture_sent":true})),
                            },
                            Pending::Finish,
                        )?;
                    }
                    (Some(Pending::Finish), ChannelRouteOutcome::Updated) => {}
                    (pending, outcome) => {
                        return Err(ClientError::handler(format!(
                            "unexpected native RPC result: known={} {outcome:?}",
                            pending.is_some(),
                        )));
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn outbound(
        &mut self,
        handle: &ClientHandle,
        request: OutboundRequest,
        pending: Pending,
    ) -> ClientResult<()> {
        self.start(handle, ChannelRouteOperation::Outbound { request }, pending)
    }

    fn start(
        &mut self,
        handle: &ClientHandle,
        operation: ChannelRouteOperation,
        pending: Pending,
    ) -> ClientResult<()> {
        let (config, version) = self.config.as_ref().expect("configured bridge");
        let id = ChannelRouteClient::new(handle.clone()).start(
            config.session.clone(),
            operation,
            *version,
        )?;
        assert!(self.pending.insert(id, pending).is_none());
        Ok(())
    }

    fn record(&self, kind: &str, detail: &impl serde::Serialize) -> ClientResult<()> {
        let (config, _) = self.config.as_ref().expect("configured bridge");
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&config.trace)
            .map_err(|error| ClientError::handler(error.to_string()))?;
        writeln!(file, "{}", json!({"kind":kind,"detail":detail}))
            .map_err(|error| ClientError::handler(error.to_string()))
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    TauExtensionRunner::new(NativeBridge).run(stdin(), stdout(), State::default())?;
    Ok(())
}
