//! Parse socket exposure targets without looking them up or dialing them.
use std::net::SocketAddr;

use socket2::SockAddr;

/// A backend to resolve and connect to in the shell extension's namespace.
pub(super) enum Target {
    /// Absolute Unix path, encoded and length-checked during setup.
    Unix(SockAddr),
    /// Numeric TCP address; IPv6 can carry a numeric scope ID.
    Numeric(SocketAddr),
    /// DNS or local resolver name and TCP port.
    Host(String, u16),
}

impl Target {
    /// Validate syntax before asking the broker to create a listener.
    pub(super) fn parse(mut text: String) -> Result<Self, &'static str> {
        if text.starts_with('/') {
            if text.contains('\0') {
                return Err("Unix socket path contains NUL");
            }
            return SockAddr::unix(text)
                .map(Self::Unix)
                .map_err(|_| "invalid Unix socket path");
        }
        if let Ok(addr) = text.parse::<SocketAddr>() {
            return if addr.port() == 0 {
                Err("socket target port must be nonzero")
            } else {
                Ok(Self::Numeric(addr))
            };
        }
        let invalid =
            "expected an absolute Unix socket path or TCP host:nonzero-port (bracket IPv6)";
        let (host, port) = text.rsplit_once(':').ok_or(invalid)?;
        let port = parse_port(port).ok_or(invalid)?;
        if !valid_resolver_name(host) {
            return Err(invalid);
        }
        text.truncate(host.len());
        Ok(Self::Host(text, port))
    }
}

fn parse_port(text: &str) -> Option<u16> {
    if !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok().filter(|&port| port != 0)
}

fn valid_resolver_name(host: &str) -> bool {
    let name = host.strip_suffix('.').unwrap_or(host);
    name.len() <= 253
        // Don't send malformed dotted IPv4 addresses to the name resolver.
        && !name.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        && name.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                // Local resolver aliases (for example in hosts files) can use `_`.
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        })
}
