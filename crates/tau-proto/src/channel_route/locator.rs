use std::fmt::{self, Write as _};
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::ExtensionName;

/// A decoded selector component, distinct from a native resource identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RouteSegment<'a> {
    /// Literal name (including the empty topic).
    Name(&'a str),
    /// Selector with an explicit native kind, such as `dm:dpc`.
    Qualified {
        /// Lowercase ASCII selector kind.
        kind: &'a str,
        /// Literal selector value.
        value: &'a str,
    },
}

/// Canonical, bounded, printable selector prefixed by configured instance.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct RouteLocator(String);

impl RouteLocator {
    /// Encode whole segments; a literal colon cannot impersonate a qualifier.
    pub fn new(
        instance: &ExtensionName,
        segments: &[RouteSegment<'_>],
    ) -> Result<Self, &'static str> {
        if segments.is_empty() || segments.len() > 16 {
            return Err("expected 1 to 16 route segments");
        }
        let mut text = instance.as_str().to_owned();
        for segment in segments {
            text.push('/');
            let value = match *segment {
                RouteSegment::Name(value) => value,
                RouteSegment::Qualified { kind, value } => {
                    if !valid_kind(kind) || value.is_empty() {
                        return Err("invalid route qualifier");
                    }
                    text.push_str(kind);
                    text.push(':');
                    value
                }
            };
            if value.len() > 4096 || value.chars().any(char::is_control) {
                return Err("invalid route name");
            }
            for byte in value.bytes() {
                if literal(byte) {
                    text.push(char::from(byte));
                } else {
                    write!(text, "%{byte:02X}").expect("string write");
                }
            }
        }
        text.parse()
    }

    /// Borrow the bare canonical spelling used in stored and wire data.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Format a native address for display and tool calls, even when the bare
    /// spelling names a peer.
    pub fn message_address(&self) -> String {
        format!("!{self}")
    }

    /// Parse a tool address in compact, legacy-prefixed, or bare form.
    pub fn parse_tool_address(address: &str) -> Result<Self, &'static str> {
        address
            .strip_prefix("!route:")
            .or_else(|| address.strip_prefix('!'))
            .unwrap_or(address)
            .parse()
    }

    /// Borrow the configured instance prefix without decoding any names.
    pub fn instance(&self) -> &str {
        self.0.split_once('/').expect("validated locator").0
    }

    /// Decode literal UTF-8 names and preserve the distinction from qualifiers.
    pub fn segments(&self) -> impl Iterator<Item = (Option<&str>, String)> + '_ {
        self.0.split('/').skip(1).map(|segment| {
            let (kind, name) = parts(segment);
            (kind, decode(name).expect("validated locator"))
        })
    }
}

impl FromStr for RouteLocator {
    type Err = &'static str;
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if text.len() > 4096 {
            return Err("route locator exceeds 4096 bytes");
        }
        let (instance, path) = text.split_once('/').ok_or("missing resource")?;
        ExtensionName::parse(instance).map_err(|_| "invalid route instance")?;
        for (index, segment) in path.split('/').enumerate() {
            if 16 <= index {
                return Err("too many route segments");
            }
            let (kind, name) = parts(segment);
            if kind.is_some_and(|k| !valid_kind(k) || name.is_empty()) {
                return Err("invalid route qualifier");
            }
            if name.is_empty() && (index == 0 || index + 1 != path.split('/').count()) {
                return Err("only a final topic may be empty");
            }
            decode(name)?;
        }
        Ok(Self(text.to_owned()))
    }
}
impl TryFrom<String> for RouteLocator {
    type Error = &'static str;
    fn try_from(text: String) -> Result<Self, Self::Error> {
        text.parse()
    }
}
impl fmt::Display for RouteLocator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
fn parts(s: &str) -> (Option<&str>, &str) {
    s.split_once(':').map_or((None, s), |(k, v)| (Some(k), v))
}
fn valid_kind(k: &str) -> bool {
    !k.is_empty() && k.len() <= 32 && k.bytes().all(|b| b.is_ascii_lowercase())
}
fn literal(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"-._~#".contains(&b)
}
fn decode(s: &str) -> Result<String, &'static str> {
    let mut buf = Vec::with_capacity(s.len());
    let mut bytes = s.bytes();
    while let Some(b) = bytes.next() {
        if literal(b) {
            buf.push(b);
        } else if b == b'%' {
            let mut nibble = || match bytes.next() {
                Some(c @ b'0'..=b'9') => Ok(c - b'0'),
                Some(c @ b'A'..=b'F') => Ok(c - b'A' + 10),
                _ => Err("invalid route escape"),
            };
            let b = nibble()? * 16 + nibble()?;
            if literal(b) {
                return Err("redundant route escape");
            }
            buf.push(b);
        } else {
            return Err("unescaped route byte");
        }
    }
    let name = String::from_utf8(buf).map_err(|_| "invalid UTF-8 route name")?;
    if name.chars().any(char::is_control) {
        return Err("control character in route name");
    }
    Ok(name)
}
