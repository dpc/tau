//! Framed VM callbacks. A callback has authority only while its exact VM and
//! outer snippet still own the active slot; Python supplies no agent identity.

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
use crate::{AgentId, Harness};

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Request {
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
    Wait {
        handle: u64,
    },
    Select {
        handles: Vec<u64>,
    },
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
    pub(crate) fn admit_source(
        &mut self,
        intent: &Intent,
        shell: bool,
        session_full: bool,
    ) -> Result<Admission, &'static str> {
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
        let admission = vm.events.allocate(session_full)?;
        let Admission::Live(handle) = admission else {
            return Ok(admission);
        };
        vm.calls.insert(
            intent.request.call_id.clone(),
            super::RoutedSource {
                handle,
                shell,
                next_sequence: 0,
                stream_bytes: 0,
            },
        );
        Ok(admission)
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
        let outer = active.call().id.clone();
        let reflect = matches!(request, Request::Signature { .. });
        let (namespace, name, arguments) = match request {
            Request::Wait { handle } => {
                vm.events.wait(handle, reply);
                return;
            }
            Request::Select { handles } => {
                vm.events.select(handles, reply);
                return;
            }
            Request::Import { namespace, name } | Request::Signature { namespace, name } => {
                (namespace, name, None)
            }
            Request::Call {
                namespace,
                name,
                arguments,
            } => (namespace, name, Some(arguments)),
        };
        let result: Result<_, &'static str> = (|| {
            let visible = ToolName::try_new(name)
                .filter(|_| namespace == "functions")
                .ok_or("unknown tool namespace or name")?;
            let target = self.exec_target(&key.0, &outer, &visible)?;
            let Some(arguments) = arguments else {
                if reflect {
                    return Ok(Some(json!({"ok":target.signature(self, &visible)})));
                }
                return Ok(Some(json!({"ok":true})));
            };
            let request = self.prepare_exec_request(&key.0, &visible, arguments, &target)?;
            let intent = Arc::new(Intent {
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
