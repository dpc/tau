use std::io::{self, Read, Write};

use monty::{ReplFunctionCall, ReplNameLookup};
use monty_types::unstable::{self, MontyNode};
use monty_types::{
    CallArgs, ExcType, ExtFunctionResult, MontyException, MontyObject, MontyUuid, NameLookupResult,
    ObjectRef,
};
use serde::ser::{Error as _, SerializeMap, SerializeSeq};
use serde::{Serialize, Serializer};
use serde_json::Value;

use crate::watchdog::FeedBudget;
use crate::wire::{self, Failure, ReplyBudget};

mod terminal;

// Two lanes of VM-local operations. A Future exposes only the low
// 64 bits (the host handle); Monty retains the full token across feeds.
const UPDATE: u128 = 1 << 64;

const MAX_ARG_DEPTH: usize = 64;
const FUNCTIONS: &str = "functions";
// Only callbacks on the instance (not its type or other objects) address tools.
const TOOLS_CLASS: MontyUuid = MontyUuid::from_u128(1);
const TOOLS_INSTANCE: MontyUuid = MontyUuid::from_u128(2);
// Not a Python identifier. Only a successful host import mints this callable.
const TOOL_PREFIX: &str = "$tau-tool:";

fn is_bare_tool(name: &str) -> bool {
    // Same public names as the Python prompt's exec_bare_tools capability.
    matches!(
        name,
        "read" | "edit" | "apply_patch" | "shell" | "exec_command"
    )
}

#[derive(Serialize)]
struct HostFrame<'a> {
    /// The operation requested from the parent.
    host: &'a Request<'a>,
}

#[derive(Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Request<'a> {
    Notify {
        text: &'a str,
    },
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
    PendingCalls,
    Recall {
        handle: u64,
    },
    AsyncCall {
        namespace: &'a str,
        name: &'a str,
        arguments: Arguments<'a>,
    },
}

/// Resolves host globals and authorizes first-class tool bindings.
/// Monty may retain resolved values across feeds; calls and signatures
/// still go through the host's live grant checks.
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
            "notify" | "recall" | "pending_calls" | "next_update" | "import_tool" | "signature"
            | "print_image" | "image" | "audio" | "finish" | "print_user",
        ) => MontyObject::function(name, None).into(),
        (None, "ToolError") => terminal::tool_error_type().into(),
        (object_id, name)
            if object_id == Some(TOOLS_INSTANCE) || (object_id.is_none() && is_bare_tool(name)) =>
        {
            let request = Request::Import {
                namespace: FUNCTIONS,
                name,
            };
            match exchange(&request, input, output, budget)? {
                Ok(value) => request.answer(value)?.into(),
                Err(error) => error.into(),
            }
        }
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

/// Ordinary replies, one new operation, or a non-consuming recovery snapshot.
pub(super) enum Answer {
    Immediate(ExtFunctionResult),
    Future(u128),
    Inventory(Vec<u128>),
}

impl<T: Into<ExtFunctionResult>> From<T> for Answer {
    fn from(value: T) -> Self {
        Self::Immediate(value.into())
    }
}

/// Serves an authorized bridge operation or raises a Python exception in place.
pub(super) fn dispatch(
    call: &ReplFunctionCall,
    input: &mut impl Read,
    output: &mut impl Write,
    budget: &mut FeedBudget<'_>,
    capture: &mut crate::print_capture::PrintCapture,
    delivery: &mut Delivery,
) -> io::Result<Answer> {
    if call.is_async {
        return Ok(ExtFunctionResult::NotFound(call.function_name.clone()).into());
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
        (None, "notify") => {
            let Some(text) = parameters(&call.args, ["text"]).and_then(|[v]| v.as_str()) else {
                return Ok(type_error("notify expects one text string").into());
            };
            if text.trim().is_empty() || text.len() > 8192 {
                return Ok(value_error("notify expects nonblank text up to 8 KiB").into());
            }
            Ok(Request::Notify { text })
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
        (None, "pending_calls") => {
            if parameters(&call.args, []).is_none() {
                return Ok(type_error("pending_calls takes no arguments").into());
            }
            Ok(Request::PendingCalls)
        }
        (None, name @ ("next_update" | "recall")) => {
            let recall = name == "recall";
            let Some(h) =
                parameters(&call.args, [if recall { "id" } else { "handle" }]).and_then(|[h]| {
                    match unstable::node(h) {
                        MontyNode::Int(v) => u64::try_from(*v).ok(),
                        MontyNode::BigInt(v) => u64::try_from(v).ok(),
                        _ => None,
                    }
                    .filter(|h| *h != 0)
                })
            else {
                return Ok(type_error(if recall {
                    "expected recall(id) with a positive integer"
                } else {
                    "expected next_update(f.handle)"
                })
                .into());
            };
            if !recall {
                return Ok(Answer::Future(UPDATE | u128::from(h)));
            }
            Ok(Request::Recall { handle: h })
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
        // Monty can call a global without looking it up first. Call and
        // Import both check the same host grant; no extra import is needed.
        (None, name) if is_bare_tool(name) => tool_call(FUNCTIONS, name, &call.args),
        (None, name) => {
            let Some(binding) = name.strip_prefix(TOOL_PREFIX) else {
                return Ok(ExtFunctionResult::NotFound(name.to_owned()).into());
            };
            // Bound in the name instead of a separate table, so unused bindings
            // live and die with their Monty values.
            tool = serde_json::from_str::<(String, String)>(binding).map_err(io::Error::other)?;
            tool_call(&tool.0, &tool.1, &call.args)
        }
        (_, name) => return Ok(ExtFunctionResult::NotFound(name.to_owned()).into()),
    };

    let request = match request {
        Ok(request) => request,
        Err(error) => return Ok(error.into()),
    };
    let value = match exchange(&request, input, output, budget)? {
        Ok(value) => value,
        Err(error) => return Ok(error.into()),
    };
    match request {
        Request::PendingCalls => inventory(value),
        Request::AsyncCall { .. } => Ok(Answer::Future(u128::from(reply_handle(&value)?))),
        request => Ok(request.answer(value)?.into()),
    }
}

fn inventory(value: Value) -> io::Result<Answer> {
    // At most 1024 live calls + reserved cancel + 1024 unread terminals.
    let handles: Vec<u64> = serde_json::from_value(value)?;
    if handles.len() > 2049
        || handles.first() == Some(&0)
        || !handles.windows(2).all(|w| w[0] < w[1])
    {
        return Err(io::Error::other("invalid host inventory"));
    }
    Ok(Answer::Inventory(
        handles.into_iter().map(u128::from).collect(),
    ))
}

fn tool_call<'a>(
    namespace: &'a str,
    name: &'a str,
    args: &'a CallArgs,
) -> Result<Request<'a>, MontyException> {
    let mut positional = args.args();
    let arguments = if let Some(value) = positional.next() {
        if namespace != FUNCTIONS || name != "apply_patch" {
            return Err(type_error("tools accept keyword arguments only"));
        }
        let patch = value
            .as_str()
            .filter(|_| positional.len() == 0 && args.kwargs().len() == 0)
            .ok_or_else(|| {
                type_error("apply_patch expects one positional patch string or patch=")
            })?;
        Arguments::PositionalPatch(patch)
    } else {
        Arguments::Keywords(args)
    };
    Ok(Request::AsyncCall {
        namespace,
        name,
        arguments,
    })
}

/// Exchange one bounded frame. Only the host wait suspends the feed budget.
fn exchange(
    request: &Request<'_>,
    input: &mut impl Read,
    output: &mut impl Write,
    budget: &mut FeedBudget<'_>,
) -> io::Result<Result<Value, MontyException>> {
    let frame = HostFrame { host: request };
    let bytes = match wire::encode(&frame) {
        Ok(bytes) => bytes,
        Err(error) => return Ok(Err(type_error(error))),
    };
    // Recall returns the same retained event as await, rather than a control
    // value. Charge it before decoding, even though it needs no resolver
    // header.
    let mut replies = matches!(request, Request::Recall { .. }).then(ReplyBudget::new);
    request_value(bytes, replies.as_mut(), input, output, budget)
}

fn request_value(
    bytes: Vec<u8>,
    replies: Option<&mut ReplyBudget>,
    input: &mut impl Read,
    output: &mut impl Write,
    budget: &mut FeedBudget<'_>,
) -> io::Result<Result<Value, MontyException>> {
    Ok(
        match wire::exchange(bytes, replies, input, output, budget)? {
            Ok(value) => Ok(value),
            Err(Failure::Memory) => Err(memory_error()),
            Err(Failure::Interrupt) => Err(MontyException::new(ExcType::KeyboardInterrupt, None)),
            Err(Failure::Host(message)) => {
                Err(MontyException::new(ExcType::RuntimeError, Some(message)))
            }
        },
    )
}

fn memory_error() -> MontyException {
    MontyException::new(
        ExcType::MemoryError,
        Some("tool results exceed the worker memory budget".into()),
    )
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
            Self::Notify { .. } => Ok(MontyObject::none()),
            Self::Signature { .. } => Ok(python(value)),
            Self::Recall { .. } => terminal::answer(value),
            Self::PendingCalls | Self::AsyncCall { .. } => unreachable!("handled by dispatch"),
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

/// A keyword object or a raw string that the host must authorize as a patch.
enum Arguments<'a> {
    Keywords(&'a CallArgs),
    PositionalPatch(&'a str),
}

impl Serialize for Arguments<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let args = match self {
            Self::Keywords(args) => args,
            Self::PositionalPatch(patch) => return serializer.serialize_str(patch),
        };
        let mut object = serializer.serialize_map(None)?;
        for (key, value) in args.kwargs() {
            let key = key
                .as_str()
                .ok_or_else(|| S::Error::custom("expected a keyword string"))?;
            object.serialize_entry(key, &JsonArgument { value, depth: 0 })?;
        }
        object.end()
    }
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

/// Resolve at most one interested future, never bulk-decode results. An
/// oversized event settles only that future; unrelated work remains readable.
pub(super) fn resolve(
    tokens: &[(u32, u128)],
    input: &mut impl Read,
    output: &mut impl Write,
    budget: &mut FeedBudget<'_>,
) -> io::Result<Result<(u32, ExtFunctionResult), MontyException>> {
    if tokens.is_empty() {
        return Ok(Err(value_error("no interested futures")));
    }
    let bytes = resolver_window(tokens)?;
    let header = match request_value(bytes, None, input, output, budget)? {
        Ok(value) => value,
        Err(error) => return Ok(Err(error)),
    };
    let (handle, update): (u64, bool) = serde_json::from_value(header)?;
    let key = u128::from(handle) | if update { UPDATE } else { 0 };
    let &(id, _) = tokens
        .iter()
        .find(|(_, token)| *token == key)
        .ok_or_else(|| io::Error::other("unexpected host resolution"))?;
    budget.pause()?;
    let result = match wire::receive(Some(&mut ReplyBudget::new()), input, budget)? {
        Err(Failure::Memory) => memory_error().into(),
        Err(_) => return Err(io::Error::other("invalid resolution body")),
        Ok(event) => {
            if let Some(message) = event.get("invalid").and_then(Value::as_str) {
                value_error(message).into()
            } else if update {
                if !event.is_null()
                    && !event
                        .as_object()
                        .is_some_and(|v| v.len() == 1 && v.contains_key("update"))
                {
                    return Err(io::Error::other("invalid progress event"));
                }
                python(event).into()
            } else {
                terminal::answer(event)?.into()
            }
        }
    };
    Ok(Ok((id, result)))
}

fn resolver_window(tokens: &[(u32, u128)]) -> io::Result<Vec<u8>> {
    // One host response wakes one local awaiter. Duplicate readers compete
    // for consecutive updates. Two lanes of 4096 u64s fit the 200 KiB frame.
    // More than 1025 distinct handles always includes a settled, expired or
    // unknown handle, so a full window cannot park and starve omitted work.
    let mut window = std::collections::BTreeMap::<u64, [bool; 2]>::new();
    for &(_, token) in tokens {
        let h = token as u64;
        if window.len() < 4096 || window.contains_key(&h) {
            window.entry(h).or_default()[usize::from(token & UPDATE != 0)] = true;
        }
    }
    let mut updates = Vec::new();
    let mut terminals = Vec::new();
    for (h, [terminal, update]) in window {
        if terminal {
            terminals.push(h);
        }
        if update {
            updates.push(h);
        }
    }
    let request =
        serde_json::json!({"host":{"op":"resolve","terminals":terminals,"updates":updates}});
    wire::encode(&request).map_err(io::Error::other)
}
