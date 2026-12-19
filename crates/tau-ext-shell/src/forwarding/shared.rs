//! Live bearer tools. Owners are one agent load in this shell, never references
//! reconstructed from a transcript.
mod dial;
mod registry;
mod relay;
mod setup;
mod target;
#[cfg(test)]
mod tests;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::thread;

use registry::Controls;
pub(crate) use registry::Registry;
use tau_proto::{
    CborValue, Event, ToolCancelled, ToolResult, ToolResultKind, ToolSpec, ToolStarted,
};

use crate::argument::argument_text;
use crate::display::ToolFailure;
use crate::tool_lifecycle::ToolLifecycle;
use crate::{ExtConfig, Output, send_tool_failure, tool_tags};

/// Separate disabled-by-default tool group: selecting shell tools shouldn't
/// implicitly grant delegation.
pub(crate) fn specs() -> [ToolSpec; 3] {
    [
        spec(
            "socket_expose",
            "target",
            "{socket: str, handle: str}",
            "Delegate an absolute Unix socket path or a TCP host:port (bracket IPv6) reachable from this shell. Share only the secret tau-socket reference with the intended connector. Transcripts can retain it.",
        ),
        spec(
            "socket_forward",
            "socket",
            "{path: str, handle: str}",
            "Attach a tau-socket reference and return a local Unix socket path. Anyone with access to the path can connect.",
        ),
        spec(
            "socket_close",
            "handle",
            "{}",
            "Revoke your exposure (all users) or forward (only this path) by its local handle. Interrupts live connections.",
        ),
    ]
}

fn spec(name: &str, arg: &str, result: &str, description: &str) -> ToolSpec {
    ToolSpec {
        name: tau_proto::ToolName::new(name),
        model_visible_name: None,
        provider_scope: None,
        tool_type: tau_proto::ToolType::Function,
        exec_signature: Some(format!("(*, {arg}: str) -> {result}")),
        description: Some(description.into()),
        parameters: Some(serde_json::json!({
            "type":"object","properties":{(arg):{"type":"string","minLength":1}},
            "required":[arg],"additionalProperties":false
        })),
        format: None,
        tags: tool_tags(&["socket:share", tau_proto::TURN_MANIPULATOR_TOOL_TAG]),
        enabled_by_default: false,
        cancellable: true,
        background_support: None,
        examples: vec![],
    }
}

struct Slot(Arc<AtomicUsize>);
impl Slot {
    fn acquire(counter: &Arc<AtomicUsize>) -> Option<Self> {
        counter
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n < 8).then_some(n + 1)
            })
            .ok()?;
        Some(Self(counter.clone()))
    }
}
impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// One job's captured owner and runtime-wide budgets.
pub(crate) struct Caller {
    /// Exact load captured before scheduling.
    owner: Weak<Controls>,
    /// Runtime-wide control limit.
    slots: Arc<AtomicUsize>,
    /// Runtime-wide relay limit.
    streams: Arc<AtomicUsize>,
}

impl Caller {
    /// Run only on a scheduler worker, never on the SDK dispatch loop.
    pub(crate) fn dispatch(
        self,
        invoke: ToolStarted,
        cfg: &ExtConfig,
        tx: &Output,
        lifecycle: &ToolLifecycle,
    ) {
        let event = match self.run(&invoke, cfg, tx, lifecycle) {
            Ok(result) => {
                let mut display = crate::display::ok_display(crate::tools::request_label(
                    invoke.tool_name.as_str(),
                    &invoke.arguments,
                ));
                if let Some(handle) = tau_proto::cbor_text_field(&result, "handle") {
                    display
                        .info_chips
                        .push(crate::tools::socket_handle_label(Some(&handle)));
                }
                Event::ToolResult(ToolResult {
                    captured_output: None,
                    presentation: Default::default(),
                    call_id: invoke.call_id,
                    tool_name: invoke.tool_name,
                    tool_type: tau_proto::ToolType::Function,
                    result,
                    provider_content: vec![],
                    kind: ToolResultKind::Final,
                    display: Some(display),
                    originator: invoke.originator,
                })
            }
            Err(_) if lifecycle.effect_cancel_requested() => Event::ToolCancelled(ToolCancelled {
                output: None,
                captured_output: None,
                presentation: Default::default(),
                call_id: invoke.call_id,
                tool_name: invoke.tool_name,
                tool_type: tau_proto::ToolType::Function,
                display: None,
            }),
            Err(msg) => {
                let _ = send_tool_failure(invoke, ToolFailure::new(msg), tx);
                return;
            }
        };
        let _ = tx.report_tool_terminal(event);
    }

    fn run(
        &self,
        invoke: &ToolStarted,
        cfg: &ExtConfig,
        tx: &Output,
        lifecycle: &ToolLifecycle,
    ) -> Result<CborValue, String> {
        let owner = self
            .owner
            .upgrade()
            .ok_or("socket tools disabled or owner unavailable")?;
        if invoke.tool_name == "socket_close" {
            let handle = argument_text(&invoke.arguments, "handle")?;
            Self::close(&owner, &handle, lifecycle)?;
            return Ok(CborValue::Map(vec![]));
        }
        let slot = Slot::acquire(&self.slots).ok_or("socket control limit reached")?;
        if lifecycle.effect_cancel_requested() {
            return Err("cancelled".into());
        }
        let setup = setup::prepare(invoke, cfg, tx, self.streams.clone())?;
        self.install(&owner, setup, slot, lifecycle)
    }

    fn close(owner: &Controls, handle: &str, lifecycle: &ToolLifecycle) -> Result<(), String> {
        let mut guard = owner.lock().expect("socket controls");
        if lifecycle.effect_cancel_requested() {
            return Err("cancelled".into());
        }
        guard
            .as_mut()
            .and_then(|m| m.remove(handle))
            .ok_or("unknown socket handle")?;
        Ok(())
    }

    fn install(
        &self,
        owner: &Controls,
        setup: setup::Setup,
        slot: Slot,
        lifecycle: &ToolLifecycle,
    ) -> Result<CborValue, String> {
        // Serialize commit with unload. A cancelled/retired setup drops its
        // newly obtained control without ever starting a relay.
        let mut guard = owner.lock().expect("socket controls");
        let map = guard.as_mut().ok_or("socket owner retired")?;
        if lifecycle.effect_cancel_requested() {
            return Err("cancelled".into());
        }
        let handle = format!("{:032x}", rand::random::<u128>());
        let cleanup = handle.clone();
        let weak = self.owner.clone();
        thread::Builder::new()
            .name("socket-control".into())
            .spawn(move || {
                (setup.worker)();
                if let Some(owner) = weak.upgrade()
                    && let Some(map) = owner.lock().expect("socket controls").as_mut()
                {
                    map.remove(&cleanup);
                }
            })
            .map_err(|e| e.to_string())?;
        map.insert(
            handle.clone(),
            registry::LiveControl {
                _control: setup.control,
                _slot: slot,
            },
        );
        Ok(CborValue::Map(vec![
            setup.field,
            ("handle".into(), handle.into()),
        ]))
    }
}
