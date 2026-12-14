use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicU64, Ordering};

use monty_types::unstable::{self, MontyNode};
use monty_types::{CallArgs, ExcType, ExtFunctionResult, MontyException, MontyObject, MontyUuid};
use serde_json::Value;

use super::{Request, exchange, handle_argument, python, type_error};
use crate::watchdog::FeedBudget;

const MAX_HANDLES: usize = 1024;
const TOOL_ERROR_CLASS: MontyUuid = MontyUuid::from_u128(3);
// The lower IDs are reserved for the Tools class, its instance, and ToolError.
static NEXT_ERROR_INSTANCE: AtomicU64 = AtomicU64::new(4);

/// Budgets decoded values while the interpreter is suspended, including the
/// final list assembly and its import into the VM.
pub(super) struct ReplyBudget {
    /// Unspent portion of the interpreter's soft limit at the start of the
    /// wait.
    remaining: usize,
}

impl ReplyBudget {
    pub(super) fn new() -> Self {
        Self {
            remaining: crate::remaining_memory(),
        }
    }

    /// Four copies of the compact wire value alone must fit. The fixed
    /// overhead in `charge` more than covers counting the `{"ok":…}` wrapper.
    pub(super) fn admits_frame(&self, size: usize) -> bool {
        size <= self.remaining.min(crate::remaining_memory()) / 4
    }

    /// Conservatively charge strings, containers and their entries before
    /// decoding. A small JSON frame can expand into thousands of arena nodes.
    pub(super) fn charge(&mut self, wire: &[u8]) -> bool {
        let mut quoted = false;
        let mut escaped = false;
        let mut slots = 1;
        for &byte in wire {
            if quoted {
                if escaped {
                    escaped = false;
                } else if byte == b'\\' {
                    escaped = true;
                } else if byte == b'"' {
                    quoted = false;
                }
            } else {
                quoted = byte == b'"';
                slots += usize::from(matches!(byte, b'"' | b'{' | b'[' | b':' | b','));
            }
        }
        // Allow for simultaneous JSON, Monty arena and interpreter storage,
        // geometric container growth, and the envelope/class nodes.
        let cost = 4096 + slots * 512 + wire.len() * 4;
        let Some(remaining) = self.remaining.checked_sub(cost) else {
            return false;
        };
        self.remaining = remaining;
        true
    }
}

/// Returns the shared Python type used by terminal failure values.
pub(super) fn tool_error_type() -> MontyObject {
    MontyObject::class_type("ToolError", TOOL_ERROR_CLASS, true, false, [])
}

/// Waits once per handle, without batching host replies or using async Python.
pub(super) fn dispatch(
    args: &CallArgs,
    input: &mut impl Read,
    output: &mut impl Write,
    budget: &mut FeedBudget<'_>,
) -> io::Result<ExtFunctionResult> {
    let (handles, group) = match handle_arguments(args) {
        Ok(handles) => handles,
        Err(error) => return Ok(error.into()),
    };
    let mut replies = ReplyBudget::new();
    let mut results = Vec::with_capacity(handles.len());
    for handle in handles {
        let request = Request::Wait {
            handle,
            replies: &mut replies,
        };
        match exchange(request, input, output, budget)? {
            Ok(value) if !group => return Ok(value.into()),
            Ok(value) => results.push(value),
            Err(error) => return Ok(error.into()),
        }
    }
    Ok(MontyObject::list(results).into())
}

fn handle_arguments(args: &CallArgs) -> Result<(Vec<u64>, bool), MontyException> {
    fn invalid_handles() -> MontyException {
        type_error("wait expects positive integer handles or a list or tuple of them")
    }
    fn check_group_len(len: usize) -> Result<(), MontyException> {
        if len <= MAX_HANDLES {
            Ok(())
        } else {
            Err(MontyException::new(
                ExcType::ValueError,
                Some(format!("wait supports at most {MAX_HANDLES} handles")),
            ))
        }
    }
    let mut values = args.args();
    let first = values.next().ok_or_else(invalid_handles)?;
    if args.kwargs().len() != 0 {
        return Err(invalid_handles());
    }
    if values.len() == 0 {
        if let MontyNode::List(ids) | MontyNode::Tuple(ids) = unstable::node(first) {
            check_group_len(ids.len())?;
            let handles = ids
                .iter()
                .map(|id| handle_argument(unstable::child(first, *id)))
                .collect::<Option<Vec<_>>>()
                .ok_or_else(invalid_handles)?;
            return Ok((handles, true));
        }
        return Ok((
            vec![handle_argument(first).ok_or_else(invalid_handles)?],
            false,
        ));
    }
    check_group_len(values.len() + 1)?;
    let handles = std::iter::once(first)
        .chain(values)
        .map(handle_argument)
        .collect::<Option<Vec<_>>>()
        .ok_or_else(invalid_handles)?;
    Ok((handles, true))
}

/// Converts a host terminal event into its direct value or a typed failure.
pub(super) fn answer(value: Value) -> io::Result<MontyObject> {
    let Value::Object(mut event) = value else {
        return Err(invalid_terminal());
    };
    match (
        event.remove("result"),
        event.remove("error"),
        event.remove("cancelled"),
    ) {
        (Some(result), None, None) if event.is_empty() => Ok(python(result)),
        (None, Some(Value::String(message)), None) => {
            let details = event.remove("details").unwrap_or(Value::Null);
            if !event.is_empty() {
                return Err(invalid_terminal());
            }
            Ok(tool_error(message, details, false))
        }
        (None, None, Some(Value::Bool(true))) if event.is_empty() => {
            Ok(tool_error("tool call cancelled", Value::Null, true))
        }
        _ => Err(invalid_terminal()),
    }
}

fn invalid_terminal() -> io::Error {
    io::Error::other("expected a host wait terminal event")
}

fn tool_error(message: impl Into<String>, details: Value, cancelled: bool) -> MontyObject {
    let instance = NEXT_ERROR_INSTANCE.fetch_add(1, Ordering::Relaxed);
    MontyObject::class_instance(
        tool_error_type(),
        MontyUuid::from_u128(u128::from(instance)),
        [
            (MontyObject::string("message"), MontyObject::string(message)),
            (MontyObject::string("details"), python(details)),
            (
                MontyObject::string("cancelled"),
                MontyObject::bool(cancelled),
            ),
        ],
    )
}
