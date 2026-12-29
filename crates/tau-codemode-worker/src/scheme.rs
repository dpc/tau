//! One restricted Scheme session per worker, using the same transport and
//! process limits as the Monty worker. The interpreter never owns stdio.
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::time::Duration;

use serde::Serialize;
use serde_json::Value as Json;
use tau_scheme::{Eval, Host, Value, Vm};

use crate::print_capture::PrintCapture;
use crate::shared::*;
use crate::watchdog::{FeedBudget, Watchdog};
use crate::wire::{self, Failure, ReplyBudget};

const HOST: &[&str] = &[
    "import-tool",
    "signature",
    "wait",
    "select",
    "print",
    "display",
    "newline",
    "print-image",
    "audio",
    "finish",
    "print-user",
];

/// Serve one restricted Scheme VM in a dedicated worker process.
pub fn run_scheme() -> io::Result<()> {
    monty_alloc::set_hard_limit(Some(HEAP_BYTES + 4 * 1024 * 1024)).map_err(io::Error::other)?;
    let mut vm = Vm::new(HOST);
    let watchdog = Watchdog::new(Duration::from_secs(3));
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    while let Some(code) = read_frame(&mut input, MAX_CODE + 1, "exec code exceeds 32 KiB")? {
        // A mandatory policy byte precedes the untrusted source in every feed.
        let [mode @ (0 | 1), source @ ..] = code.as_slice() else {
            protocol_error()
        };
        let mut budget = watchdog.feed();
        budget.resume()?;
        let mut host = Bridge {
            input: &mut input,
            output: &mut output,
            budget: &mut budget,
            capture: PrintCapture::default(),
            delivery: Delivery::Open,
            auto_wait: *mode == 1,
            implicit_wait: false,
        };
        let mut result = vm
            .feed(str::from_utf8(source).map_err(io::Error::other)?, &mut host)
            .and_then(|v| {
                v.display(MAX_OUTPUT)
                    .map_err(|_| "exec outcome exceeds 16 KiB".into())
            });
        let text = match &mut result {
            Ok(s) | Err(s) => s,
        };
        if text.len() > MAX_OUTPUT {
            text.truncate(text.floor_char_boundary(MAX_OUTPUT));
        }
        let printed = host.capture.finish(text, |name, s| {
            vm.bind(name, Value::string(s));
            true
        });
        let (finish, print_user) = match host.delivery {
            Delivery::Final(text) if result.is_ok() => (Some(text), None),
            Delivery::Conversation(text) if result.is_ok() => (None, Some(text)),
            _ => (None, None),
        };
        let mut frame = Vec::new();
        ciborium::into_writer(
            &Outcome {
                implicit_wait: host.implicit_wait,
                printed,
                result,
                finish,
                print_user,
            },
            &mut frame,
        )
        .map_err(io::Error::other)?;
        budget.pause()?;
        write_frame(&mut output, &frame)?;
    }
    Ok(())
}

enum Delivery {
    Open,
    Images,
    Final(String),
    Conversation(String),
    Invalid,
}

struct Bridge<'a, 'b> {
    input: &'a mut dyn Read,
    output: &'a mut dyn Write,
    budget: &'a mut FeedBudget<'b>,
    capture: PrintCapture,
    delivery: Delivery,
    /// Policy selected by the prompt for this feed.
    auto_wait: bool,
    /// Whether a read actually requested a terminal.
    implicit_wait: bool,
}

#[derive(Serialize)]
struct Frame<'a> {
    host: Request<'a>,
}
#[derive(Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Request<'a> {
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
        arguments: BTreeMap<&'a str, &'a Value>,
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
    PrintImage {
        arguments: BTreeMap<&'a str, &'a Value>,
    },
    PrintAudio {
        arguments: BTreeMap<&'a str, &'a Value>,
    },
}

impl Bridge<'_, '_> {
    fn exchange(&mut self, request: Request<'_>, replies: Option<&mut ReplyBudget>) -> Eval<Json> {
        let bytes = wire::encode(&Frame { host: request })?;
        self.checkpoint()?;
        match wire::exchange(
            bytes,
            replies,
            &mut self.input,
            &mut self.output,
            self.budget,
        ) {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(Failure::Memory)) => Err("tool results exceed the worker memory budget".into()),
            Ok(Err(Failure::Interrupt)) => Err("KeyboardInterrupt".into()),
            Ok(Err(Failure::Host(message))) => Err(message),
            Err(_) => protocol_error(),
        }
    }
    fn wait(&mut self, args: &[Value]) -> Eval<Value> {
        let mut budget = ReplyBudget::new();
        let group = match args {
            [] => return Err("wait expects handles or a list".into()),
            [one] if one.items().is_err() => return self.terminal(one.handle()?, &mut budget),
            [list] => list.items()?,
            many => many,
        };
        if group.len() > 1024 {
            return Err("expected at most 1024 handles".into());
        }
        let ids = handles(group)?;
        if let [id] = ids.as_slice() {
            return Value::list(vec![self.terminal(*id, &mut budget)?]);
        }

        // A failed later read must not consume a ready prefix. Keep the
        // synthetic value for duplicates, even if retention changes mid-wait.
        let consumed = Value::failure("tool result already consumed".into(), Json::Null, false)?;
        let mut duplicates = BTreeMap::<u64, Value>::new();
        let mut results = Vec::with_capacity(ids.len());
        let mut consume = Vec::new();
        for handle in ids {
            if let Some(value) = duplicates.get(&handle) {
                results.push(value.clone());
                continue;
            }
            let Json::Array(mut pair) =
                self.exchange(Request::Peek { handle }, Some(&mut budget))?
            else {
                protocol_error()
            };
            let [Json::Bool(retained), _] = pair.as_slice() else {
                protocol_error()
            };
            let retained = *retained;
            let value = Self::decode_terminal(pair.pop().expect("event"))?;
            // Only the host can distinguish actual tool errors from missing
            // handles. A retained error still consumes the handle once.
            let duplicate = if retained {
                consume.push(handle);
                consumed.clone()
            } else {
                value.clone()
            };
            duplicates.insert(handle, duplicate);
            results.push(value);
        }
        let list = Value::list(results)?;
        if !consume.is_empty() {
            self.exchange(Request::Consume { handles: consume }, None)?;
        }
        Ok(list)
    }
    fn terminal(&mut self, handle: u64, budget: &mut ReplyBudget) -> Eval<Value> {
        Self::decode_terminal(self.exchange(Request::Wait { handle }, Some(budget))?)
    }
    fn decode_terminal(event: Json) -> Eval<Value> {
        let Json::Object(mut event) = event else {
            protocol_error()
        };
        match (
            event.remove("result"),
            event.remove("error"),
            event.remove("cancelled"),
        ) {
            (Some(value), None, None) if event.is_empty() => Value::from_json(value),
            (None, Some(Json::String(message)), None) => {
                let details = event.remove("details").unwrap_or(Json::Null);
                if !event.is_empty() {
                    protocol_error()
                }
                Value::failure(message, details, false)
            }
            (None, None, Some(Json::Bool(true))) if event.is_empty() => {
                Value::failure("tool call cancelled".into(), Json::Null, true)
            }
            _ => protocol_error(),
        }
    }
    fn stage(&mut self, name: &str, args: &[Value]) -> Eval<Value> {
        if !matches!(
            std::mem::replace(&mut self.delivery, Delivery::Invalid),
            Delivery::Open
        ) {
            return Err("use finish or print-user once, without media".into());
        }
        let [text] = args else {
            return Err("expected one text string".into());
        };
        let text = text.text()?;
        if text.trim().is_empty() || text.len() > MAX_OUTPUT {
            return Err("expected nonblank text up to 16 KiB".into());
        }
        self.delivery = if name == "finish" {
            Delivery::Final(text.into())
        } else {
            Delivery::Conversation(text.into())
        };
        Ok(Value::void())
    }
    fn media(&mut self, name: &str, args: &[Value]) -> Eval<Value> {
        if matches!(
            self.delivery,
            Delivery::Final(_) | Delivery::Conversation(_)
        ) {
            self.delivery = Delivery::Invalid;
            return Err("cannot combine media with finish or print-user".into());
        }
        self.delivery = Delivery::Images;
        let Some((key, options)) = args.split_first() else {
            return Err("expected blob key".into());
        };
        key.text()?;
        let mut arguments = Value::fields(options)?;
        if arguments
            .keys()
            .any(|k| name == "audio" || !matches!(*k, "mode" | "region"))
        {
            return Err("invalid media options".into());
        }
        arguments.insert("key", key);
        let request = if name == "audio" {
            Request::PrintAudio { arguments }
        } else {
            Request::PrintImage { arguments }
        };
        let label = self.exchange(request, None)?;
        self.capture
            .append(label.as_str().unwrap_or_else(|| protocol_error()));
        Ok(Value::void())
    }
}

// Frame corruption is never a catchable Scheme error. Retire the process
// without attempting to reuse the stream or replay host operations.
fn protocol_error() -> ! {
    std::process::exit(1)
}

fn handles(values: &[Value]) -> Eval<Vec<u64>> {
    values.iter().map(Value::handle).collect()
}

impl Host for Bridge<'_, '_> {
    fn checkpoint(&self) -> Eval<()> {
        if self.budget.elapsed() >= Duration::from_millis(250) {
            return Err("active time limit exceeded".into());
        }
        if remaining_memory() == 0 {
            return Err("worker memory limit exceeded".into());
        }
        Ok(())
    }
    fn read_result(&mut self, value: &Value) -> Eval<Value> {
        if !self.auto_wait {
            return Ok(value.clone());
        }
        value.read_terminal(|id| {
            let result = self.terminal(id, &mut ReplyBudget::new())?;
            self.implicit_wait = true;
            Ok(result)
        })
    }
    fn invoke(&mut self, namespace: &str, name: &str, args: &[Value]) -> Eval<Value> {
        let arguments = Value::fields(args)?;
        let id = self.exchange(
            Request::Call {
                namespace,
                name,
                arguments,
            },
            None,
        )?;
        Ok(Value::launched(
            id.as_u64()
                .filter(|n| *n > 0)
                .unwrap_or_else(|| protocol_error()),
        ))
    }
    fn call(&mut self, name: &str, args: &[Value]) -> Eval<Value> {
        match (name, args) {
            ("import-tool", [namespace, tool]) => {
                let namespace = namespace.text()?;
                let name = tool.text()?;
                self.exchange(Request::Import { namespace, name }, None)?;
                Ok(Value::tool(namespace, name))
            }
            ("signature", [tool]) => {
                let (namespace, name) = tool.binding()?;
                Value::from_json(self.exchange(Request::Signature { namespace, name }, None)?)
            }
            ("wait", _) => self.wait(args),
            ("select", [list]) => {
                let handles = handles(list.items()?)?;
                let event =
                    self.exchange(Request::Select { handles }, Some(&mut ReplyBudget::new()))?;
                match &event {
                    Json::Null => {}
                    Json::Array(pair)
                        if pair.len() == 2 && pair[0].as_u64().is_some_and(|id| 0 < id) => {}
                    _ => protocol_error(),
                }
                Value::from_json(event)
            }
            ("print", _) | ("display", [_]) | ("newline", []) => {
                for (i, v) in args.iter().enumerate() {
                    self.checkpoint()?;
                    if 0 < i {
                        self.capture.append(" ")
                    }
                    self.read_result(v)?
                        .write_display(&mut *self)
                        .map_err(|e| e.to_string())?;
                }
                if name != "display" {
                    self.capture.append("\n")
                }
                Ok(Value::void())
            }
            ("finish" | "print-user", _) => self.stage(name, args),
            ("print-image" | "audio", _) => self.media(name, args),
            _ => Err(format!("wrong arguments for {name}")),
        }
    }
}

// Interpreter display targets only the bounded print capture. Keep charging
// active time even after its retained prefix is full: shared lists can print
// exponentially more data than they occupy.
impl Write for Bridge<'_, '_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.checkpoint().map_err(io::Error::other)?;
        self.capture
            .append(str::from_utf8(bytes).map_err(io::Error::other)?);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
