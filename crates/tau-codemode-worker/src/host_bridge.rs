use std::io::{self, Read, Write};

use monty::{ReplFunctionCall, ReplNameLookup};
use monty_types::unstable::{self, MontyNode};
use monty_types::{
    CallArgs, ExcType, ExtFunctionResult, MontyException, MontyObject, MontyUuid, NameLookupResult,
    ObjectRef,
};
use serde::ser::{Error as _, SerializeMap, SerializeSeq};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::Value;
use serde_json::value::RawValue;

use crate::watchdog::FeedBudget;
use crate::write_frame;

mod wait;

// Keep in sync with tau-harness/src/codemode/process.rs.
const MAX_REQUEST: usize = 200 * 1024;
const MAX_CONTROL_REPLY: usize = 200 * 1024;
const MAX_EVENT_REPLY: usize = 6656 * 1024;
const MAX_ARG_DEPTH: usize = 64;
const FUNCTIONS: &str = "functions";
// Only callbacks on the instance (not its type or other objects) address tools.
const TOOLS_CLASS: MontyUuid = MontyUuid::from_u128(1);
const TOOLS_INSTANCE: MontyUuid = MontyUuid::from_u128(2);
// Not a Python identifier. Only a successful host import mints this callable.
const TOOL_PREFIX: &str = "$tau-tool:";

#[derive(Serialize)]
struct HostFrame<'a> {
    /// The operation requested from the parent.
    host: Request<'a>,
}

#[derive(Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Request<'a> {
    PrintAudio {
        arguments: AudioArguments<'a>,
        #[serde(skip)]
        capture: &'a mut crate::print_capture::PrintCapture,
    },
    PrintImage {
        arguments: ImageArguments<'a>,
        #[serde(skip)]
        capture: &'a mut crate::print_capture::PrintCapture,
    },
    Import {
        namespace: &'a str,
        name: &'a str,
    },
    Signature {
        namespace: &'a str,
        name: &'a str,
    },
    Call {
        namespace: &'a str,
        name: &'a str,
        arguments: Arguments<'a>,
    },
    Select {
        handles: Handles<'a>,
        #[serde(skip)]
        replies: wait::ReplyBudget,
    },
    Wait {
        handle: u64,
        #[serde(skip)]
        replies: &'a mut wait::ReplyBudget,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Reply<'a> {
    // Borrow until the event's expanded size or control frame size is checked.
    #[serde(borrow)]
    Ok(&'a RawValue),
    Error(&'a RawValue),
    Interrupt(bool),
}

/// Resolves host globals and authorizes first-class tool bindings.
pub(super) fn lookup(
    lookup: &ReplNameLookup,
    input: &mut impl Read,
    output: &mut impl Write,
    budget: &mut FeedBudget<'_>,
) -> io::Result<NameLookupResult> {
    let name = lookup.name.as_str();
    Ok(match (lookup.object_id(), name) {
        (None, "tools") => MontyObject::class_instance(
            MontyObject::class_type("Tools", TOOLS_CLASS, true, false, []),
            TOOLS_INSTANCE,
            [],
        )
        .into(),
        (
            None,
            "import_tool" | "signature" | "select" | "wait" | "print_image" | "image" | "audio"
            | "finish" | "print_user",
        ) => MontyObject::function(name, None).into(),
        (None, "ToolError") => wait::tool_error_type().into(),
        (Some(TOOLS_INSTANCE), name) => match exchange(
            Request::Import {
                namespace: FUNCTIONS,
                name,
            },
            input,
            output,
            budget,
        )? {
            Ok(value) => value.into(),
            Err(error) => error.into(),
        },
        _ => NameLookupResult::Undefined,
    })
}

/// Per-feed state; a caught validation error must not leave an answer armed.
pub(super) enum Delivery {
    Open,
    Images,
    Final(String),
    Conversation(String),
    Invalid,
}

impl Delivery {
    fn stage(&mut self, name: &str, args: &CallArgs) -> Result<MontyObject, MontyException> {
        // Mirror tau_proto::EXEC_FINAL_MAX_BYTES in the standalone worker.
        const MAX_BYTES: usize = 16 * 1024;
        match std::mem::replace(self, Self::Invalid) {
            Self::Open => {}
            Self::Images => {
                return Err(value_error(
                    "cannot combine finish or print_user with media helpers",
                ));
            }
            Self::Final(_) | Self::Conversation(_) | Self::Invalid => {
                return Err(value_error(
                    "use either finish or print_user once per snippet",
                ));
            }
        }
        let Some(text) = parameters(args, ["text"]).and_then(|[value]| value.as_str()) else {
            return Err(type_error(format!("{name} expects one text string")));
        };
        if text.len() > MAX_BYTES || text.trim().is_empty() {
            return Err(value_error(&format!(
                "{name} expects nonblank text up to 16 KiB"
            )));
        }
        *self = if name == "finish" {
            Self::Final(text.to_owned())
        } else {
            Self::Conversation(text.to_owned())
        };
        Ok(MontyObject::none())
    }
}

fn value_error(message: &str) -> MontyException {
    MontyException::new(ExcType::ValueError, Some(message.to_owned()))
}

/// Serves an authorized bridge operation or raises a Python exception in place.
pub(super) fn dispatch(
    call: &ReplFunctionCall,
    input: &mut impl Read,
    output: &mut impl Write,
    budget: &mut FeedBudget<'_>,
    capture: &mut crate::print_capture::PrintCapture,
    delivery: &mut Delivery,
) -> io::Result<ExtFunctionResult> {
    if call.is_async {
        return Ok(ExtFunctionResult::NotFound(call.function_name.clone()));
    }
    let tool;
    let request = match (call.object_id, call.function_name.as_str()) {
        // Monty also emits a method callback named `__call__` for bare
        // `tools()`. Only public attribute names can address a tool here.
        (Some(TOOLS_INSTANCE), name) if !name.starts_with('_') => {
            tool_call(FUNCTIONS, name, &call.args)
        }
        (Some(TOOLS_INSTANCE), "__call__") => {
            return Ok(type_error("tools is a namespace, not a callable").into());
        }
        (None, name @ ("finish" | "print_user")) => {
            return Ok(match delivery.stage(name, &call.args) {
                Ok(value) => value.into(),
                Err(error) => error.into(),
            });
        }
        (None, name @ ("print_image" | "image" | "audio")) => {
            if matches!(delivery, Delivery::Final(_) | Delivery::Conversation(_)) {
                *delivery = Delivery::Invalid;
                return Ok(
                    value_error("cannot combine finish or print_user with media helpers").into(),
                );
            }
            *delivery = Delivery::Images;
            if name == "audio" {
                let Some([key]) =
                    parameters(&call.args, ["key"]).and_then(|[key]| Some([key.as_str()?]))
                else {
                    return Ok(type_error("expected audio(key) with one blob key string").into());
                };
                Ok(Request::PrintAudio {
                    arguments: AudioArguments { key },
                    capture,
                })
            } else {
                Ok(Request::PrintImage {
                    arguments: ImageArguments(&call.args),
                    capture,
                })
            }
        }
        (None, "import_tool") => {
            let Some([namespace, name]) = parameters(&call.args, ["namespace", "name"])
                .and_then(|[namespace, name]| Some([namespace.as_str()?, name.as_str()?]))
            else {
                return Ok(type_error("import_tool expects namespace and name strings").into());
            };
            Ok(Request::Import { namespace, name })
        }
        (None, "signature") => {
            let binding = parameters(&call.args, ["tool"]).and_then(|[value]| {
                let MontyNode::Function { name, .. } = unstable::node(value) else {
                    return None;
                };
                name.strip_prefix(TOOL_PREFIX)
            });
            let Some(binding) = binding else {
                return Ok(type_error("signature expects a bound tool").into());
            };
            tool = serde_json::from_str::<(String, String)>(binding).map_err(io::Error::other)?;
            Ok(Request::Signature {
                namespace: &tool.0,
                name: &tool.1,
            })
        }
        (None, "select") => {
            let Some([handles]) = parameters(&call.args, ["handles"]) else {
                return Ok(
                    type_error("select expects one list of positive integer handles").into(),
                );
            };
            Ok(Request::Select {
                handles: Handles(handles),
                replies: wait::ReplyBudget::new(),
            })
        }
        (None, "wait") => return wait::dispatch(&call.args, input, output, budget),
        (None, name) => {
            let Some(binding) = name.strip_prefix(TOOL_PREFIX) else {
                return Ok(ExtFunctionResult::NotFound(name.to_owned()));
            };
            // Bound in the name instead of a separate table, so unused bindings
            // live and die with their Monty values.
            tool = serde_json::from_str::<(String, String)>(binding).map_err(io::Error::other)?;
            tool_call(&tool.0, &tool.1, &call.args)
        }
        (_, name) => return Ok(ExtFunctionResult::NotFound(name.to_owned())),
    };

    Ok(match request {
        Ok(request) => match exchange(request, input, output, budget)? {
            Ok(value) => value.into(),
            Err(error) => error.into(),
        },
        Err(error) => error.into(),
    })
}

fn tool_call<'a>(
    namespace: &'a str,
    name: &'a str,
    args: &'a CallArgs,
) -> Result<Request<'a>, MontyException> {
    if args.args().len() != 0 {
        return Err(type_error("tools accept keyword arguments only"));
    }
    Ok(Request::Call {
        namespace,
        name,
        arguments: Arguments(args),
    })
}

/// Exchange one bounded frame. Only the host wait suspends the feed budget.
fn exchange(
    request: Request<'_>,
    input: &mut impl Read,
    output: &mut impl Write,
    budget: &mut FeedBudget<'_>,
) -> io::Result<Result<MontyObject, MontyException>> {
    let mut frame = HostFrame { host: request };
    let mut bytes = FrameBuffer(Vec::new());
    if let Err(error) = serde_json::to_writer(&mut bytes, &frame) {
        return Ok(Err(type_error(error.to_string())));
    }
    budget.pause()?;
    write_frame(output, &bytes.0)?;
    drop(bytes);
    let replies = match &mut frame.host {
        Request::Wait { replies, .. } => Some(&mut **replies),
        Request::Select { replies, .. } => Some(replies),
        _ => None,
    };
    let reply = read_reply(input, replies.as_deref())?;
    budget.resume()?;
    let Some(reply) = reply else {
        return Ok(Err(memory_error()));
    };
    let result = match serde_json::from_slice(&reply)? {
        Reply::Error(message) => {
            if reply.len() > MAX_CONTROL_REPLY {
                return Err(io::Error::other("oversized host error"));
            }
            Err(MontyException::new(
                ExcType::RuntimeError,
                Some(serde_json::from_str(message.get())?),
            ))
        }
        Reply::Interrupt(true) => Err(MontyException::new(ExcType::KeyboardInterrupt, None)),
        Reply::Interrupt(false) => return Err(io::Error::other("invalid host interrupt reply")),
        Reply::Ok(value) => {
            let json = value.get();
            // A drained selection returns null without consuming an event.
            if json != "null" && replies.is_some_and(|budget| !budget.charge(json.as_bytes())) {
                return Ok(Err(memory_error()));
            }
            Ok(frame.host.answer(serde_json::from_str(json)?)?)
        }
    };
    Ok(result)
}

fn memory_error() -> MontyException {
    MontyException::new(
        ExcType::MemoryError,
        Some("tool results exceed the worker memory budget".into()),
    )
}

/// A valid but unaffordable event has already been consumed at the host.
/// Drain just that frame so the next exchange can use the same stream.
fn read_reply(
    input: &mut impl Read,
    replies: Option<&wait::ReplyBudget>,
) -> io::Result<Option<Vec<u8>>> {
    let mut header = [0; 4];
    input.read_exact(&mut header)?;
    let mut size = u32::from_be_bytes(header) as usize;
    if MAX_EVENT_REPLY < size {
        return Err(io::Error::other("oversized host reply"));
    }
    // Always read small frames so interrupts and callback errors take
    // precedence over memory pressure, even late in a grouped wait.
    if MAX_CONTROL_REPLY < size {
        let Some(replies) = replies else {
            return Err(io::Error::other("oversized host control reply"));
        };
        if !replies.admits_frame(size) {
            let mut scratch = [0; 8192];
            while 0 < size {
                let chunk = size.min(scratch.len());
                input.read_exact(&mut scratch[..chunk])?;
                size -= chunk;
            }
            return Ok(None);
        }
    }
    let mut body = vec![0; size];
    input.read_exact(&mut body)?;
    Ok(Some(body))
}

impl Request<'_> {
    fn answer(self, value: Value) -> io::Result<MontyObject> {
        match self {
            Self::PrintImage { capture, .. } | Self::PrintAudio { capture, .. } => {
                capture.append(
                    value
                        .as_str()
                        .ok_or_else(|| io::Error::other("expected image label"))?,
                );
                Ok(MontyObject::none())
            }
            Self::Import { namespace, name } => {
                let binding = serde_json::to_string(&(namespace, name))?;
                Ok(MontyObject::function(
                    format!("{TOOL_PREFIX}{binding}"),
                    None,
                ))
            }
            Self::Signature { .. } => Ok(python(value)),
            Self::Call { .. } => Ok(unsigned_int(reply_handle(&value)?)),
            Self::Select { .. } => match value {
                Value::Null => Ok(MontyObject::none()),
                Value::Array(items) => {
                    let [handle, event] = <[_; 2]>::try_from(items)
                        .map_err(|_| io::Error::other("expected a host select reply pair"))?;
                    Ok(MontyObject::tuple([
                        unsigned_int(reply_handle(&handle)?),
                        python(event),
                    ]))
                }
                _ => Err(io::Error::other(
                    "expected a host select reply pair or null",
                )),
            },
            Self::Wait { .. } => wait::answer(value),
        }
    }
}

fn reply_handle(value: &Value) -> io::Result<u64> {
    value
        .as_u64()
        .filter(|handle| *handle > 0)
        .ok_or_else(|| io::Error::other("expected a positive host handle"))
}

fn unsigned_int(value: u64) -> MontyObject {
    i64::try_from(value).map_or_else(|_| MontyObject::bigint(value.into()), MontyObject::int)
}

fn python(value: Value) -> MontyObject {
    match value {
        Value::Null => MontyObject::none(),
        Value::Bool(value) => MontyObject::bool(value),
        Value::Number(value) => {
            if let Some(value) = value.as_i64() {
                MontyObject::int(value)
            } else if let Some(value) = value.as_u64() {
                unsigned_int(value)
            } else {
                MontyObject::float(value.as_f64().expect("JSON float"))
            }
        }
        Value::String(value) => MontyObject::string(value),
        Value::Array(values) => MontyObject::list(values.into_iter().map(python)),
        Value::Object(values) => MontyObject::dict(
            values
                .into_iter()
                .map(|(key, value)| (MontyObject::string(key), python(value))),
        ),
    }
}

fn parameters<'a, const N: usize>(
    args: &'a CallArgs,
    names: [&str; N],
) -> Option<[ObjectRef<'a>; N]> {
    let mut bound = [None; N];
    for (index, value) in args.args().enumerate() {
        *bound.get_mut(index)? = Some(value);
    }
    for (name, value) in args.kwargs() {
        let name = name.as_str()?;
        let slot = &mut bound[names.iter().position(|param| *param == name)?];
        if slot.replace(value).is_some() {
            return None;
        }
    }
    if bound.iter().all(Option::is_some) {
        Some(bound.map(|arg| arg.expect("all parameters are bound")))
    } else {
        None
    }
}

fn type_error(message: impl Into<String>) -> MontyException {
    MontyException::new(ExcType::TypeError, Some(message.into()))
}

/// A writer that enforces the frame bound before buffering the JSON.
struct FrameBuffer(Vec<u8>);

impl Write for FrameBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if MAX_REQUEST - self.0.len() < bytes.len() {
            return Err(io::Error::other("host request exceeds 200 KiB"));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Audio accepts one blob key without raster options.
#[derive(Serialize)]
struct AudioArguments<'a> {
    /// Caller-provided reference, validated by the utility.
    key: &'a str,
}

/// Bind the single positional argument without materializing a Python object.
struct ImageArguments<'a>(&'a CallArgs);

impl Serialize for ImageArguments<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut object = serializer.serialize_map(None)?;
        let mut args = self.0.args();
        let mut key = args.next();
        if args.next().is_some() {
            return Err(S::Error::custom("only key can be positional"));
        }
        for (name, value) in self.0.kwargs() {
            match name.as_str() {
                Some("key") if key.is_none() => key = Some(value),
                Some("region") if matches!(unstable::node(value), MontyNode::None) => {}
                Some(name @ ("region" | "mode")) => {
                    object.serialize_entry(name, &JsonArgument { value, depth: 0 })?
                }
                _ => {
                    return Err(S::Error::custom(
                        "expected print_image(key, *, mode, region)",
                    ));
                }
            }
        }
        object.serialize_entry(
            "key",
            key.and_then(|v| v.as_str())
                .ok_or_else(|| S::Error::custom("expected a blob key string"))?,
        )?;
        object.end()
    }
}

/// The validated keyword object for a tool call.
struct Arguments<'a>(&'a CallArgs);

impl Serialize for Arguments<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut object = serializer.serialize_map(None)?;
        for (key, value) in self.0.kwargs() {
            let key = key
                .as_str()
                .ok_or_else(|| S::Error::custom("expected a keyword string"))?;
            object.serialize_entry(key, &JsonArgument { value, depth: 0 })?;
        }
        object.end()
    }
}

/// The validated list of handles a select can wait for.
struct Handles<'a>(ObjectRef<'a>);

impl Serialize for Handles<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let MontyNode::List(ids) = unstable::node(self.0) else {
            return Err(S::Error::custom("select expects a list of handles"));
        };
        let mut list = serializer.serialize_seq(Some(ids.len()))?;
        for id in ids {
            let handle = handle_argument(unstable::child(self.0, *id))
                .ok_or_else(|| S::Error::custom("select expects positive integer handles"))?;
            list.serialize_element(&handle)?;
        }
        list.end()
    }
}

fn handle_argument(value: ObjectRef<'_>) -> Option<u64> {
    match unstable::node(value) {
        MontyNode::Int(value) => u64::try_from(*value).ok(),
        MontyNode::BigInt(value) => u64::try_from(value).ok(),
        _ => None,
    }
    .filter(|handle| *handle > 0)
}

/// Streams a strict JSON subset of Monty values without expanding shared nodes
/// into a second tree before the output limit can be checked.
struct JsonArgument<'a> {
    /// The value being visited in the argument arena.
    value: ObjectRef<'a>,
    /// The number of surrounding containers, also bounding traversal of cycles.
    depth: usize,
}

impl Serialize for JsonArgument<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.depth >= MAX_ARG_DEPTH {
            return Err(S::Error::custom(
                "tool arguments are cyclic or too deeply nested",
            ));
        }
        let value = self.value;
        let child = |id| Self {
            value: unstable::child(value, id),
            depth: self.depth + 1,
        };
        match unstable::node(value) {
            MontyNode::None => serializer.serialize_none(),
            MontyNode::Bool(value) => serializer.serialize_bool(*value),
            MontyNode::Int(value) => serializer.serialize_i64(*value),
            MontyNode::BigInt(value) => serializer.serialize_u64(
                u64::try_from(value)
                    .map_err(|_| S::Error::custom("tool integer is outside JSON range"))?,
            ),
            MontyNode::Float(value) if value.is_finite() => serializer.serialize_f64(*value),
            MontyNode::String(value) => serializer.serialize_str(value),
            MontyNode::List(ids) => {
                let mut list = serializer.serialize_seq(Some(ids.len()))?;
                for id in ids {
                    list.serialize_element(&child(*id))?;
                }
                list.end()
            }
            MontyNode::Dict(pairs) => {
                let mut object = serializer.serialize_map(Some(pairs.len()))?;
                for (key, value) in pairs {
                    let key = child(*key).value.as_str().ok_or_else(|| {
                        S::Error::custom("tool argument dict keys must be strings")
                    })?;
                    object.serialize_entry(key, &child(*value))?;
                }
                object.end()
            }
            _ => Err(S::Error::custom("tool arguments must be JSON values")),
        }
    }
}
