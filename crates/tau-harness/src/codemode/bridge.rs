//! Framed VM callbacks. A callback has authority only while its exact VM and
//! outer snippet still own the active slot; Python supplies no agent identity.

use std::borrow::Cow;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender, SyncSender};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use tau_proto::{ToolCallId, ToolName};

use super::{Admission, Key, Runtime};
use crate::event::{HarnessCommand, HarnessEvent};
use crate::harness::invalid_tool_call::Rejection;
use crate::{AgentId, Harness};

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Request {
    Notify {
        text: String,
    },
    PrintAudio {
        arguments: Value,
    },
    PrintImage {
        arguments: Value,
    },
    Import {
        namespace: String,
        name: String,
    },
    Signature {
        namespace: String,
        name: String,
    },
    Call {
        namespace: String,
        name: String,
        arguments: Value,
    },
    AsyncCall {
        namespace: String,
        name: String,
        arguments: Value,
    },
    PendingCalls,
    Recall {
        handle: u64,
    },
    Resolve {
        terminals: Vec<u64>,
        updates: Vec<u64>,
    },
    Wait {
        handle: u64,
    },
    Peek {
        handle: u64,
    },
    Consume {
        handles: Vec<u64>,
    },
    Select {
        handles: Vec<u64>,
    },
}

/// Distinguish a cancelled feed from an invalid nested request.
pub(crate) enum AdmitError {
    Interrupted,
    Invalid(&'static str),
}

impl From<&'static str> for AdmitError {
    fn from(error: &'static str) -> Self {
        Self::Invalid(error)
    }
}

impl Request {
    fn starts_work(&self) -> bool {
        matches!(
            self,
            Self::Call { .. }
                | Self::AsyncCall { .. }
                | Self::PrintImage { .. }
                | Self::PrintAudio { .. }
                | Self::Notify { .. }
        )
    }

    /// Keep the installed workers in sync with the host. In particular, never
    /// launch a side effect through an old Python worker which returns an int
    /// where the caller now expects an awaitable.
    fn supports(&self, interpreter: super::Interpreter) -> bool {
        use super::Interpreter;
        match self {
            Self::Call { .. }
            | Self::Wait { .. }
            | Self::Peek { .. }
            | Self::Consume { .. }
            | Self::Select { .. } => interpreter == Interpreter::Scheme,
            Self::Notify { .. }
            | Self::AsyncCall { .. }
            | Self::Resolve { .. }
            | Self::Recall { .. }
            | Self::PendingCalls => interpreter == Interpreter::Python,
            _ => true,
        }
    }
}

/// Private reply path from a suspended worker through the central event loop.
pub(crate) struct Callback {
    key: Key,
    incarnation: Arc<AtomicBool>,
    request: Request,
    reply: SyncSender<Value>,
}

impl Callback {
    pub(super) fn exchange(
        key: &Key,
        incarnation: &Arc<AtomicBool>,
        request: Request,
        child: &mut std::process::Child,
        tx: &Sender<HarnessEvent>,
    ) -> io::Result<Value> {
        if !incarnation.load(Ordering::Acquire) || child.try_wait()?.is_some() {
            return Err(io::Error::other("VM retired"));
        }
        if !request.supports(key.1) {
            return Err(io::Error::other("incompatible exec worker protocol"));
        }
        let (reply, rx) = mpsc::sync_channel(1);
        let cmd = Self {
            key: key.clone(),
            incarnation: incarnation.clone(),
            request,
            reply,
        };
        tx.send(HarnessEvent::Command(HarnessCommand::ExecCallback(
            Box::new(cmd),
        )))
        .map_err(|error| io::Error::other(error.to_string()))?;
        loop {
            match rx.recv_timeout(Duration::from_millis(250)) {
                Ok(value) => return Ok(value),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Ok(json!({"error":"exec callback retired"}));
                }
                Err(mpsc::RecvTimeoutError::Timeout)
                    if incarnation.load(Ordering::Acquire) && child.try_wait()?.is_none() =>
                {
                    continue;
                }
                Err(_) => return Err(io::Error::other("VM retired")),
            }
        }
    }
}

/// Harness-authenticated runtime-only request intent retained through
/// interception.
pub(crate) struct Intent {
    pub(crate) print_media: Option<tau_proto::ToolMedia>,
    /// Authenticated handle selector, never inferred from a caller-supplied ID.
    cancel_handle: Option<u64>,
    /// Exact VM and outer call authorizing this operation.
    key: Key,
    incarnation: Arc<AtomicBool>,
    outer: ToolCallId,
    pub(crate) visible: ToolName,
    pub(crate) reply: SyncSender<Value>,
    /// Exact selected connection before this publication can be parked.
    pub(crate) connection: tau_proto::ConnectionId,
    /// Exact call identity and arguments; replacements cannot smuggle a
    /// different request.
    pub(crate) request: tau_proto::ToolRequest,
}

impl Intent {
    pub(crate) fn owner(&self) -> &AgentId {
        &self.key.0
    }
    pub(crate) fn outer(&self) -> &ToolCallId {
        &self.outer
    }
}

impl Runtime {
    /// Recheck the exact handle/ID pair at committed start. Neither a guessed
    /// inner ID nor an equal handle number in another VM grants authority.
    pub(crate) fn cancel_targets_child(
        &self,
        cancel: &ToolCallId,
        target: &ToolCallId,
    ) -> Result<bool, String> {
        let vm = self
            .vms
            .values()
            .find(|vm| vm.calls.contains_key(cancel) && vm.alive.load(Ordering::Acquire))
            .ok_or("unknown-tool-call")?;
        let Some(handle) = vm.calls[cancel].cancel_handle else {
            return Ok(false);
        };
        if vm
            .calls
            .get(target)
            .is_none_or(|source| source.handle != handle)
        {
            return Err("unknown-tool-call".into());
        }
        Ok(true)
    }

    /// Translate a local handle into the ordinary cancel backing's arguments.
    fn lower_cancel(
        &self,
        key: &Key,
        outer: &ToolCallId,
        args: &mut Value,
        on_invalid_selector: impl FnOnce(),
    ) -> Result<Option<u64>, &'static str> {
        let invalid = |message| {
            on_invalid_selector();
            message
        };
        let Some(handle) = args.get("handle") else {
            if args.get("tool_call_id").and_then(Value::as_str) == Some(outer.as_str()) {
                return Err(invalid("cannot cancel the calling snippet"));
            }
            return Ok(None);
        };
        if args.get("tool_call_id").is_some() {
            return Err(invalid("choose handle or tool_call_id"));
        }
        let handle = handle
            .as_u64()
            .ok_or_else(|| invalid("expected an integer handle"))?;
        let target = self.vms[key]
            .calls
            .iter()
            .find_map(|(id, source)| (source.handle == handle).then_some(id))
            .ok_or("unknown-tool-call")?;
        let args = args.as_object_mut().expect("handle keyword");
        args.remove("handle");
        args.insert("tool_call_id".into(), json!(target.as_str()));
        Ok(Some(handle))
    }

    pub(crate) fn admit_source(
        &mut self,
        intent: &Intent,
        output: super::OutputMode,
        session_full: bool,
        cancel: bool,
    ) -> Result<Option<Admission>, AdmitError> {
        let vm = self
            .vms
            .get_mut(&intent.key)
            .filter(|vm| {
                intent.incarnation.load(Ordering::Acquire)
                    && Arc::ptr_eq(&vm.alive, &intent.incarnation)
                    && vm
                        .active
                        .as_ref()
                        .is_some_and(|a| a.call().id == intent.outer)
            })
            .ok_or("exec VM retired")?;
        // Cancellation can commit while the request waits behind an
        // interceptor.
        if vm.cancelled {
            return Err(AdmitError::Interrupted);
        }
        if intent.print_media.is_some() {
            if session_full || vm.printing.is_some() {
                return Err("media preparation unavailable".into());
            }
            if vm.images.len() >= tau_proto::MAX_EXEC_IMAGES {
                return Err("media limit reached".into());
            }
            vm.printing = Some(super::Printing {
                id: intent.request.call_id.clone(),
                reply: intent.reply.clone(),
                verified: None,
            });
            return Ok(None);
        }
        let command = (output == super::OutputMode::Shell).then(|| {
            ["cmd", "command"]
                .into_iter()
                .find_map(|key| tau_proto::cbor_field(&intent.request.arguments, key)?.as_text())
                .unwrap_or_default()
        });
        let admission = vm.events.allocate(
            session_full,
            cancel,
            (intent.key.1 == super::Interpreter::Python)
                .then_some((intent.visible.as_str(), command)),
        )?;
        let Admission::Live(handle) = admission else {
            return Ok(Some(admission));
        };
        vm.calls.insert(
            intent.request.call_id.clone(),
            super::RoutedSource {
                cancel_handle: intent.cancel_handle,
                handle,
                output,
                next_sequence: 0,
                stream_bytes: 0,
            },
        );
        Ok(Some(admission))
    }
}

impl Harness {
    pub(crate) fn exec_callback(&mut self, cb: Callback) {
        let Callback {
            key,
            incarnation,
            request,
            reply,
        } = cb;
        let Some(vm) = self
            .runtime_io
            .codemode
            .vms
            .get_mut(&key)
            .filter(|vm| Arc::ptr_eq(&vm.alive, &incarnation))
        else {
            return;
        };
        let Some(active) = &vm.active else {
            return;
        };
        if request.starts_work() && (vm.cancelled || !incarnation.load(Ordering::Acquire)) {
            let _ = reply.try_send(json!({"interrupt":true}));
            return;
        }
        let outer = active.call().id.clone();
        let call_ref = active.call().call_ref;
        let reflect = matches!(request, Request::Signature { .. });
        let print_media = match request {
            Request::PrintImage { .. } => Some(tau_proto::ToolMedia::Image),
            Request::PrintAudio { .. } => Some(tau_proto::ToolMedia::Audio),
            _ => None,
        };
        let (namespace, name, arguments) = match request {
            Request::PrintImage { arguments } | Request::PrintAudio { arguments } => {
                if self.tool_call_streams_output(&key.0, &outer) {
                    let _ = reply.try_send(json!({"error":"monitor is text-only"}));
                    return;
                }
                (String::new(), String::new(), Some(arguments))
            }
            Request::Notify { text } => {
                let result = if !self.tool_call_streams_output(&key.0, &outer) {
                    json!({"error":"notify requires monitor=true on this exec call"})
                } else if self.notify_monitor(&key.0, &outer, call_ref, text) {
                    json!({"ok":null})
                } else {
                    json!({"error":"monitor output limit reached or lane closed"})
                };
                let _ = reply.try_send(result);
                return;
            }
            Request::Recall { handle } => {
                let _ = reply.try_send(vm.events.recall(handle));
                return;
            }
            Request::PendingCalls => {
                let _ = reply.try_send(json!({"ok":vm.events.pending_calls()}));
                return;
            }
            Request::Resolve { terminals, updates } => {
                vm.events.resolve(terminals, updates, reply);
                return;
            }
            Request::Wait { handle } => {
                vm.events.wait(handle, reply);
                return;
            }
            Request::Peek { handle } => {
                vm.events.peek(handle, reply);
                return;
            }
            Request::Consume { handles } => {
                vm.events.consume(handles, reply);
                return;
            }
            Request::Select { handles } => {
                vm.events.select(handles, reply);
                return;
            }
            Request::Import { namespace, name } | Request::Signature { namespace, name } => {
                (namespace, name, None)
            }
            Request::AsyncCall {
                namespace,
                name,
                arguments,
            }
            | Request::Call {
                namespace,
                name,
                arguments,
            } => (namespace, name, Some(arguments)),
        };
        let result: Result<_, Cow<'static, str>> = (|| {
            let observe = |reason| self.observe_invalid_call(&key.0, &outer, call_ref, reason);
            let (visible, target) = if let Some(media) = print_media {
                self.print_target(&key.0, &outer, media)?
            } else {
                let visible = ToolName::try_new(name)
                    .filter(|_| namespace == "functions")
                    .ok_or_else(|| {
                        if arguments.is_some() {
                            observe(Rejection::BadName);
                        }
                        "unknown tool namespace or name"
                    })?;
                let target = self
                    .exec_target(&key.0, &outer, &visible)
                    .inspect_err(|_| {
                        if arguments.is_some() {
                            self.observe_invalid_call(
                                &key.0,
                                &outer,
                                call_ref,
                                Rejection::NestedLookup(&visible),
                            );
                        }
                    })?;
                (visible, target)
            };
            let Some(mut arguments) = arguments else {
                if reflect {
                    return Ok(Some(json!({"ok":target.signature(self, &visible)})));
                }
                return Ok(Some(json!({"ok":true})));
            };
            let cancel_handle = if target.is_cancel() {
                self.runtime_io
                    .codemode
                    .lower_cancel(&key, &outer, &mut arguments, || {
                        observe(Rejection::CancelSelector);
                    })?
            } else {
                None
            };
            let request = self
                .prepare_exec_request(&key.0, &visible, arguments, &target)
                .map_err(|(reason, message)| {
                    observe(reason);
                    message
                })?;
            let mut target = target;
            self.exec_message_target(&key.0, &mut target, &request)?;
            let intent = Arc::new(Intent {
                print_media,
                cancel_handle,
                key,
                incarnation,
                outer,
                visible,
                reply: reply.clone(),
                connection: target.connection,
                request: request.clone(),
            });
            self.enqueue_exec_request(request, intent);
            Ok(None)
        })();
        match result {
            Ok(Some(value)) => {
                let _ = reply.try_send(value);
            }
            Err(error) => {
                let _ = reply.try_send(json!({"error":error}));
            }
            Ok(None) => {}
        }
    }
}
