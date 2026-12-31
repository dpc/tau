use std::io;
use std::sync::atomic::{AtomicU64, Ordering};

use monty_types::{MontyObject, MontyUuid};
use serde_json::Value;

use super::python;

const TOOL_ERROR_CLASS: MontyUuid = MontyUuid::from_u128(3);
// The lower IDs are reserved for the Tools class, its instance, and ToolError.
static NEXT_ERROR_INSTANCE: AtomicU64 = AtomicU64::new(4);

/// Returns the shared Python type used by terminal failure values.
pub(super) fn tool_error_type() -> MontyObject {
    MontyObject::class_type("ToolError", TOOL_ERROR_CLASS, true, false, [])
}

/// Converts a host terminal event into its direct value or a typed failure.
pub(super) fn answer(value: Value) -> io::Result<MontyObject> {
    let Value::Object(mut event) = value else {
        return Err(invalid_terminal());
    };
    let heading = event.remove("__tau_tool_heading");
    let display = match (
        event.remove("__tau_tool_name"),
        event.remove("__tau_tool_fmt_kind"),
    ) {
        (Some(Value::String(name)), Some(Value::String(kind))) => Some((name, kind)),
        (None, None) => None,
        _ => return Err(invalid_terminal()),
    };
    match (
        event.remove("result"),
        event.remove("error"),
        event.remove("cancelled"),
    ) {
        (Some(result), None, None) if event.is_empty() => {
            let heading = match (heading, display.as_ref().map(|(_, kind)| kind.as_str())) {
                (Some(origin), Some("shell")) => {
                    crate::shell_output::heading(origin, &result).ok_or_else(invalid_terminal)?
                }
                (None, Some("shell")) | (Some(_), _) => return Err(invalid_terminal()),
                (None, _) => String::new(),
            };
            let value = python(result).with_dict_attributes();
            Ok(match display {
                Some((name, kind)) => value.with_display_hints(name, kind, heading),
                None => value,
            })
        }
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
    io::Error::other("expected a host terminal event")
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
