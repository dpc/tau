//! Drops one canonical peer decision before the worker's receipt commits.

use std::fs::OpenOptions;
use std::io::{ErrorKind, Write, stdin, stdout};
use std::path::PathBuf;

use serde::Deserialize;
use serde_json::json;
use tau_client::{
    ClientError, ExtensionBuilder, InterceptDecision, TauExtension, TauExtensionRunner,
};
use tau_proto::channel_route::RouteRequestReceipt;
use tau_proto::{Event, EventName, EventSelector, InterceptionPriority};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    /// Claim and record the one dropped decision across daemon restarts.
    marker: PathBuf,
}

struct PeerDecisionDrop;

impl TauExtension for PeerDecisionDrop {
    type State = Option<Config>;

    fn name(&self) -> &'static str {
        "peer-decision-drop"
    }

    fn register(self, builder: &mut ExtensionBuilder<Self::State>) {
        builder
            .configure::<Config>(|cx| {
                *cx.state = Some(cx.config);
                Ok(())
            })
            .intercept(
                EventSelector::Exact(EventName::AGENT_MESSAGE_RECEIVED),
                InterceptionPriority::new(0),
                |cx| {
                    let Event::AgentMessageReceived(receipt) = cx.event() else {
                        return Ok(InterceptDecision::Pass);
                    };
                    let Some(RouteRequestReceipt::PeerDecision { request, grant, .. }) =
                        receipt.route_request.as_deref()
                    else {
                        return Ok(InterceptDecision::Pass);
                    };
                    let config = cx
                        .state
                        .as_ref()
                        .ok_or_else(|| ClientError::handler("peer decision drop not configured"))?;
                    match OpenOptions::new().write(true).create_new(true).open(&config.marker) {
                        Ok(mut marker) => {
                            writeln!(
                                marker,
                                "{}",
                                json!({"request":request,"grant":grant,"recipient":receipt.recipient_id}),
                            )
                            .and_then(|()| marker.sync_all())
                            .map_err(|error| ClientError::handler(error.to_string()))?;
                            Ok(InterceptDecision::Drop)
                        }
                        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                            Ok(InterceptDecision::Pass)
                        }
                        Err(error) => Err(ClientError::handler(error.to_string())),
                    }
                },
            );
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    TauExtensionRunner::new(PeerDecisionDrop).run(stdin(), stdout(), None)?;
    Ok(())
}
