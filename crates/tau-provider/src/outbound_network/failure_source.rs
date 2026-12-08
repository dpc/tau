//! Diagnostic-only library failure classes; never retain or format raw errors.

use std::error::Error;
use std::io::{Error as IoError, ErrorKind};

/// Closed source facts available without parsing or exposing error text.
///
/// These facts do not select routes, classify retry policy, or prove which peer
/// failed. In particular, `Connect` cannot distinguish DNS, TCP and hidden TLS
/// failures when the library does not expose their typed sources.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OutboundFailureSource {
    /// A typed rustls error is exposed in the bounded source chain.
    Tls,
    /// A typed I/O error's standard category, without its message.
    Io(ErrorKind),
    /// Reqwest rejected local request construction.
    Builder,
    /// Reqwest marked connection establishment as failed.
    Connect,
    /// Reqwest marked request transmission as failed.
    Request,
    /// Reqwest marked response body acquisition as failed.
    Body,
    /// Reqwest marked response decoding as failed.
    Decode,
    /// No supported typed classification was exposed.
    Other,
}

impl OutboundFailureSource {
    /// Inspect at most eight sources, retaining only closed type-level facts.
    pub(super) fn classify(error: &reqwest::Error) -> (Self, Option<i32>) {
        let mut source = error.source();
        let mut io_kind = None;
        let mut raw_os_error = None;
        let mut tls = false;
        for _ in 0..8 {
            let Some(current) = source else {
                break;
            };
            if current.is::<rustls::Error>() {
                tls = true;
            }
            if let Some(io) = current.downcast_ref::<IoError>() {
                io_kind.get_or_insert(io.kind());
                // Prefer the category of the error that supplies the OS code.
                if raw_os_error.is_none()
                    && let Some(code) = io.raw_os_error()
                {
                    raw_os_error = Some(code);
                    io_kind = Some(io.kind());
                }
                // I/O's Error::source may skip the wrapped error itself.
                source = io.get_ref().map(|inner| inner as &dyn Error);
            } else {
                source = current.source();
            }
        }
        let kind = if tls {
            Self::Tls
        } else if let Some(kind) = io_kind {
            Self::Io(kind)
        } else if error.is_builder() {
            Self::Builder
        } else if error.is_connect() {
            Self::Connect
        } else if error.is_body() {
            Self::Body
        } else if error.is_decode() {
            Self::Decode
        } else if error.is_request() {
            Self::Request
        } else {
            Self::Other
        };
        (kind, raw_os_error)
    }
}
