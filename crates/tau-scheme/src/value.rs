use std::cell::OnceCell;
use std::collections::BTreeMap;
use std::io::{self, Write};
use std::rc::Rc;

use serde::ser::{Error as _, SerializeMap, SerializeSeq};
use serde::{Serialize, Serializer};
use serde_json::{Number, Value as Json};

use crate::{Eval, Locals};

/// Immutable data, also used for syntax; shared subtrees are cheap to retain.
/// Constructors enforce an acyclic, bounded-depth graph even across feeds.
#[derive(Clone)]
pub struct Value(pub(crate) Rc<Node>);

pub(crate) enum Node {
    Void,
    Null,
    Bool(bool),
    Number(Number),
    String(String),
    Symbol(String),
    Primitive(&'static str),
    Handle(u64, OnceCell<Value>),
    Tool(String, String),
    List(usize, Vec<Value>),
    Object(usize, BTreeMap<String, Value>, bool),
    Lambda {
        depth: usize,
        parameters: Vec<String>,
        body: Vec<Value>,
        locals: Locals,
    },
}

pub(crate) fn depth<'a>(items: impl Iterator<Item = &'a Value>) -> Eval<usize> {
    let depth = 1 + items.map(Value::depth).max().unwrap_or(0);
    if depth > 128 {
        return Err("value too deeply nested".into());
    }
    Ok(depth)
}

impl Value {
    pub(crate) fn new(node: Node) -> Self {
        Self(Rc::new(node))
    }
    pub(crate) fn depth(&self) -> usize {
        match self.0.as_ref() {
            Node::List(d, _) | Node::Object(d, ..) | Node::Lambda { depth: d, .. } => *d,
            _ => 0,
        }
    }
    /// No displayable result.
    pub fn void() -> Self {
        Self::new(Node::Void)
    }
    /// Wrap a data string, never parsed as code.
    pub fn string(s: String) -> Self {
        Self::new(Node::String(s))
    }
    /// Construct a callable host binding.
    pub fn tool(namespace: &str, name: &str) -> Self {
        Self::new(Node::Tool(namespace.into(), name.into()))
    }
    /// Inspect an opaque tool binding.
    pub fn binding(&self) -> Eval<(&str, &str)> {
        if let Node::Tool(ns, name) = self.0.as_ref() {
            Ok((ns, name))
        } else {
            Err("expected an imported tool".into())
        }
    }
    /// Construct a proper list.
    pub fn list(items: Vec<Self>) -> Eval<Self> {
        Ok(Self::new(Node::List(depth(items.iter())?, items)))
    }
    /// Borrow list elements.
    pub fn items(&self) -> Eval<&[Self]> {
        if let Node::List(_, v) = self.0.as_ref() {
            Ok(v)
        } else {
            Err("expected a list".into())
        }
    }
    /// Borrow a string, excluding symbols.
    pub fn text(&self) -> Eval<&str> {
        if let Node::String(s) = self.0.as_ref() {
            Ok(s)
        } else {
            Err("expected a string".into())
        }
    }
    pub(crate) fn symbol(&self) -> Eval<&str> {
        if let Node::Symbol(s) = self.0.as_ref() {
            Ok(s)
        } else {
            Err("expected a symbol".into())
        }
    }
    pub(crate) fn key(&self) -> Eval<&str> {
        self.text().or_else(|_| self.symbol())
    }
    /// Wrap a tool launch result separately from plain integers.
    pub fn launched(id: u64) -> Self {
        Self::new(Node::Handle(id, OnceCell::new()))
    }
    /// Resolve a tagged handle once across all aliases. Only the host's
    /// terminal JSON data (never another handle) belongs in this cache.
    pub fn read_terminal(&self, wait: impl FnOnce(u64) -> Eval<Value>) -> Eval<Value> {
        let Node::Handle(id, cached) = self.0.as_ref() else {
            return Ok(self.clone());
        };
        if let Some(value) = cached.get() {
            return Ok(value.clone());
        }
        let value = wait(*id)?;
        Ok(cached.get_or_init(|| value).clone())
    }
    /// Extract a positive host handle without rounding.
    pub fn handle(&self) -> Eval<u64> {
        if let Node::Handle(id, _) = self.0.as_ref()
            && *id > 0
        {
            return Ok(*id);
        }
        if let Node::Number(n) = self.0.as_ref()
            && let Some(id) = n.as_u64().filter(|v| *v > 0)
        {
            return Ok(id);
        }
        Err("expected a positive handle".into())
    }
    /// Import a terminal failure distinct from ordinary data.
    pub fn failure(message: String, details: Json, cancelled: bool) -> Eval<Self> {
        Self::object(
            BTreeMap::from([
                ("message".into(), Self::string(message)),
                ("details".into(), Self::from_json(details)?),
                ("cancelled".into(), Self::new(Node::Bool(cancelled))),
            ]),
            true,
        )
    }
    pub(crate) fn object(fields: BTreeMap<String, Self>, failure: bool) -> Eval<Self> {
        Ok(Self::new(Node::Object(
            depth(fields.values())?,
            fields,
            failure,
        )))
    }
    /// Convert a JSON reply without reparsing strings as source. Callers must
    /// bound nesting before conversion (e.g. serde_json's default recursion
    /// limit); this method walks the input recursively.
    pub fn from_json(json: Json) -> Eval<Self> {
        Ok(match json {
            Json::Null => Self::new(Node::Null),
            Json::Bool(b) => Self::new(Node::Bool(b)),
            Json::Number(n) => Self::new(Node::Number(n)),
            Json::String(s) => Self::string(s),
            Json::Array(v) => Self::list(v.into_iter().map(Self::from_json).collect::<Eval<_>>()?)?,
            Json::Object(map) => Self::object(
                map.into_iter()
                    .map(|(k, v)| Ok((k, Self::from_json(v)?)))
                    .collect::<Eval<_>>()?,
                false,
            )?,
        })
    }

    /// Render data incrementally so sharing cannot cause unbounded expansion.
    pub fn display(&self, max: usize) -> Eval<String> {
        let mut output = Limited {
            bytes: Vec::new(),
            max,
        };
        self.write_display(&mut output)
            .map_err(|_| "display limit exceeded")?;
        Ok(String::from_utf8(output.bytes).expect("UTF-8 display"))
    }

    /// Stream the representation to a budgeted sink. The sink must bound
    /// bytes or execution time because a shared tree can expand exponentially.
    pub fn write_display(&self, mut output: impl Write) -> io::Result<()> {
        match self.0.as_ref() {
            Node::Void => Ok(()),
            Node::String(s) | Node::Symbol(s) => output.write_all(s.as_bytes()),
            Node::Bool(b) => output.write_all(if *b { b"#t" } else { b"#f" }),
            _ => serde_json::to_writer(
                &mut output,
                &Encoded {
                    value: self,
                    display: true,
                },
            )
            .map_err(io::Error::other),
        }
    }
}

struct Limited {
    bytes: Vec<u8>,
    max: usize,
}
impl Write for Limited {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.max - self.bytes.len() {
            return Err(io::Error::other("display limit"));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

// Only arguments use the strict serializer. Nested display can describe
// procedures and typed errors without making those values transmissible.
impl Serialize for Value {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        if self.depth() >= 64 {
            return Err(S::Error::custom("tool argument too deeply nested"));
        }
        Encoded {
            value: self,
            display: false,
        }
        .serialize(s)
    }
}
struct Encoded<'a> {
    value: &'a Value,
    display: bool,
}
impl Serialize for Encoded<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let child = |value| Encoded {
            value,
            display: self.display,
        };
        match self.value.0.as_ref() {
            Node::Null => s.serialize_none(),
            Node::Bool(x) => s.serialize_bool(*x),
            Node::Handle(id, _) => s.serialize_u64(*id),
            Node::Number(n) => n.serialize(s),
            Node::String(x) => s.serialize_str(x),
            Node::List(_, v) => {
                let mut seq = s.serialize_seq(Some(v.len()))?;
                for item in v {
                    seq.serialize_element(&child(item))?;
                }
                seq.end()
            }
            Node::Object(_, m, err) if !err || self.display => {
                let mut map = s.serialize_map(Some(m.len()))?;
                for (k, v) in m {
                    map.serialize_entry(k, &child(v))?;
                }
                map.end()
            }
            Node::Symbol(name) if self.display => s.serialize_str(name),
            Node::Void if self.display => s.serialize_str("#<void>"),
            _ if self.display => s.serialize_str("#<procedure>"),
            _ => Err(S::Error::custom("tool arguments must be JSON values")),
        }
    }
}
