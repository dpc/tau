//! User-gesture-only OSC5522 reads. No clipboard authority or payload logging.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

use super::clipboard_fence::ClipboardFence;
use super::clipboard_files::{ClipboardFiles, FILES_MIME, PasteBlob};

#[cfg(test)]
mod tests;

/// Maximum aggregate bytes admitted into Tau's blob ingestion path.
const MAX_BYTES: usize = 16 * 1024 * 1024;
/// Maximum independently decoded read chunk, as defined by OSC5522.
const MAX_CHUNK: usize = 4096;
/// Supported explicit UTF-8 and unqualified plain-text offers, in preference
/// order.
const TEXT_MIMES: [&str; 2] = ["text/plain;charset=utf-8", "text/plain"];

/// Completed clipboard content; binary originals never enter the editable
/// draft.
#[derive(Clone)]
pub enum PasteContent {
    /// Normalized text follows the existing text-paste threshold policy.
    Text(Arc<str>),
    /// Opaque PNG bytes uploaded through the ordinary blob protocol.
    Png(Arc<[u8]>),
    /// Validated copied-file originals, without remote path authority.
    Files(Arc<ClipboardFiles>),
    /// Arbitrary native MIME bytes, uploaded without interpreting their type.
    Opaque {
        /// Completed exact original bytes.
        bytes: Arc<[u8]>,
        /// Untrusted type/subtype hint, without request parameters.
        mime_type: Arc<str>,
    },
}

impl PasteContent {
    /// Borrows the retained source for aggregate admission. For copied files
    /// this includes framing; [`Self::blob`] borrows each original body.
    pub fn bytes(&self) -> &[u8] {
        match self {
            Self::Text(text) => text.as_bytes(),
            Self::Png(bytes) => bytes,
            Self::Files(files) => files.encoded(),
            Self::Opaque { bytes, .. } => bytes,
        }
    }

    /// Tests retained-source identity for explicit upload retries.
    pub fn same_source(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Text(a), Self::Text(b)) => Arc::ptr_eq(a, b),
            (Self::Png(a), Self::Png(b)) => Arc::ptr_eq(a, b),
            (Self::Files(a), Self::Files(b)) => Arc::ptr_eq(a, b),
            (
                Self::Opaque {
                    bytes: a,
                    mime_type: ma,
                },
                Self::Opaque {
                    bytes: b,
                    mime_type: mb,
                },
            ) => Arc::ptr_eq(a, b) && ma == mb,
            _ => false,
        }
    }

    /// Counts originals uploaded sequentially before grouped prompt insertion.
    pub fn blob_count(&self) -> usize {
        match self {
            Self::Files(files) => files.len(),
            Self::Text(_) | Self::Png(_) | Self::Opaque { .. } => 1,
        }
    }

    /// Borrows one exact original and its untrusted per-use hints.
    pub fn blob(&self, index: usize) -> Option<PasteBlob<'_>> {
        match self {
            Self::Files(files) => files.file(index),
            Self::Opaque { bytes, mime_type } if index == 0 => Some(PasteBlob {
                bytes,
                filename: None,
                mime_type: Some(mime_type),
            }),
            Self::Text(_) | Self::Png(_) if index == 0 => Some(PasteBlob {
                bytes: self.bytes(),
                filename: None,
                mime_type: Some(match self {
                    Self::Text(_) => "text/plain;charset=utf-8",
                    _ => "image/png",
                }),
            }),
            _ => None,
        }
    }
}

/// One unfinished unsolicited MIME offer or correlated content read.
struct Transfer {
    /// None while receiving the user gesture's MIME inventory.
    id: Option<String>,
    /// Exact requested MIME, or dot while receiving the inventory.
    mime: String,
    /// Location and optional single-use grant from the opening offer.
    authority: String,
    /// Exact grant from the opening offer; repeated DATA grants must agree.
    grant: Option<String>,
    /// Independently decoded chunks; never published before DONE.
    bytes: Vec<u8>,
    /// Whether the correlated opening OK has been received.
    opened: bool,
    /// Fixed total deadline; trickle traffic cannot extend it.
    deadline: Instant,
}

/// Sans-I/O clipboard owner shared by real and injected terminal events.
pub(super) struct ClipboardPaste {
    /// Per-owner identity prevents replies from a previous attachment matching.
    identity: String,
    /// True only after a supported mode report for the current ownership epoch.
    enabled: bool,
    /// Attachment-lifetime obligation; cancellation cannot retract queued
    /// bytes.
    stream_obligation: bool,
    /// Failed handoffs keep native mode disabled until a successful explicit
    /// retry.
    handoff_blocked: bool,
    /// Deadline for a nonblocking capability probe.
    probe: Option<Instant>,
    /// Unique read serial retained across resets to isolate late replies.
    serial: u64,
    /// At most one offer/read can own the draft.
    transfer: Option<Transfer>,
}

impl Default for ClipboardPaste {
    fn default() -> Self {
        static OWNER: AtomicU64 = AtomicU64::new(0);
        let serial = OWNER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        Self {
            identity: format!("{}-{nanos}-{serial}", std::process::id()),
            enabled: false,
            stream_obligation: false,
            handoff_blocked: false,
            probe: None,
            serial: 0,
            transfer: None,
        }
    }
}

/// Effects applied by the existing terminal input/output owner.
#[derive(Default)]
pub(super) struct Effects {
    /// Control bytes to write atomically; never logged.
    pub(super) output: Vec<u8>,
    /// Fully completed content, never a partial transfer.
    pub(super) content: Option<PasteContent>,
    /// Content-free diagnostic for the interactive user.
    pub(super) notice: Option<String>,
}

impl ClipboardPaste {
    /// Capability admitted for the current ownership epoch, not write
    /// permission.
    pub(super) fn native_available(&self) -> bool {
        self.enabled && !self.handoff_blocked
    }
    /// Starts a fresh, bounded capability probe without waiting at startup.
    pub(super) fn probe(&mut self, now: Instant) {
        self.enabled = false;
        self.transfer = None;
        self.probe = Some(now + Duration::from_secs(1));
    }

    /// Retries discovery when a terminal client may have attached since the
    /// previous probe, without disturbing an existing probe or acquisition.
    pub(super) fn focus_gained(&mut self, now: Instant) -> Effects {
        if self.enabled
            || self.handoff_blocked
            || self.busy()
            || self.probe.is_some_and(|deadline| now < deadline)
        {
            return Effects::default();
        }
        self.probe(now);
        Effects {
            output: b"\x1b[?5522$p".to_vec(),
            ..Effects::default()
        }
    }

    /// Revokes local ownership; already queued terminal bytes cannot be
    /// retracted.
    pub(super) fn reset(&mut self) {
        self.enabled = false;
        self.probe = None;
        self.transfer = None;
    }

    /// Admits supported/reset or supported/set reports only during a live
    /// probe.
    pub(super) fn mode_report(&mut self, supported: bool, now: Instant) -> Effects {
        let admitted = self.probe.take().is_some_and(|deadline| now < deadline);
        if supported && admitted && !self.handoff_blocked {
            self.stream_obligation = true;
            self.enabled = true;
            Effects {
                output: b"\x1b[?5522h".to_vec(),
                ..Effects::default()
            }
        } else {
            Effects::default()
        }
    }

    /// Requires a stream fence only after native mode was actually admitted.
    pub(super) fn needs_fence(&self) -> bool {
        self.stream_obligation
    }

    /// Blocks admission during handoff and returns a fence if native mode was
    /// previously admitted.
    pub(super) fn begin_handoff(&mut self) -> Option<ClipboardFence> {
        self.reset();
        self.handoff_blocked = true;
        self.needs_fence().then(|| {
            self.serial += 1;
            ClipboardFence::new(format!("tau-fence-{}-{}", self.identity, self.serial))
        })
    }

    /// Restores admission after reader retirement and any required fence.
    pub(super) fn finish_handoff(&mut self) {
        self.stream_obligation = false;
        self.handoff_blocked = false;
    }

    /// Indicates acquisition ownership, separate from blob upload
    /// ownership.
    pub(super) fn busy(&self) -> bool {
        self.transfer.is_some()
    }

    /// Earliest timer the input owner must service even without incoming bytes.
    pub(super) fn deadline(&self) -> Option<Instant> {
        self.transfer.as_ref().map(|t| t.deadline).or(self.probe)
    }

    /// Discards timed-out acquisition without touching the draft or retrying
    /// reads.
    pub(super) fn expire(&mut self, now: Instant) -> Effects {
        if self.probe.is_some_and(|deadline| deadline <= now) {
            self.probe = None;
        }
        if self.transfer.as_ref().is_some_and(|t| now >= t.deadline) {
            self.transfer = None;
            return Self::failure(
                "Clipboard paste timed out; draft unchanged. Paste again to retry.",
            );
        }
        Effects::default()
    }

    /// Consumes only OSC5522 read responses and user-gesture offers.
    pub(super) fn receive(&mut self, body: &[u8], now: Instant, upload_busy: bool) -> Effects {
        let Some(body) = body.strip_prefix(b"5522;") else {
            return Effects::default();
        };
        // WezTerm emits metadata-only OK, DONE and error frames without a
        // payload separator; DATA still requires one, even for empty bytes.
        let mut parts = body.splitn(2, |&byte| byte == b';');
        let metadata = parts.next().expect("first split part");
        let payload = parts.next();
        let matches_transfer = self
            .transfer
            .as_ref()
            .is_some_and(|transfer| matches_read(metadata, transfer.id.as_deref()));
        let Some(fields) = read_fields(metadata) else {
            return self.malformed_response(matches_transfer);
        };
        let status = fields["status"];
        if matches!(status, "OK" | "DONE") && payload.is_some_and(|bytes| !bytes.is_empty()) {
            return self.malformed_response(matches_transfer);
        }
        let id = fields.get("id").copied();
        if id.is_none() && status == "OK" && self.enabled {
            return self.open_offer(&fields, now, upload_busy);
        }
        let Some(transfer) = self.transfer.as_mut() else {
            return Effects::default();
        };
        if id != transfer.id.as_deref() {
            return Effects::default();
        }
        if now >= transfer.deadline {
            return self.expire(now);
        }
        if transfer.id.is_none()
            && fields
                .get("pw")
                .is_some_and(|pw| Some(*pw) != transfer.grant.as_deref())
        {
            self.transfer = None;
            return Self::failure("Clipboard paste grant changed; draft unchanged.");
        }
        match status {
            "OK" if transfer.id.is_some() && !transfer.opened => transfer.opened = true,
            "DATA" if transfer.opened => {
                let Some(payload) = payload else {
                    self.transfer = None;
                    return Self::failure(
                        "Missing clipboard DATA payload separator; draft unchanged.",
                    );
                };
                if let Err(error) = Self::append_data(transfer, &fields, payload) {
                    self.transfer = None;
                    return Self::failure(error);
                }
            }
            "DONE" if transfer.opened => {
                let transfer = self.transfer.take().expect("matched transfer");
                return self.complete(transfer, now);
            }
            "EPERM" | "EBUSY" | "ENOSYS" if transfer.id.is_some() && !transfer.opened => {
                self.transfer = None;
                return Self::failure(match status {
                    "EPERM" => "Clipboard read permission denied; draft unchanged.",
                    "EBUSY" => "Clipboard read busy; paste again to retry.",
                    _ => "Clipboard location unavailable; draft unchanged.",
                });
            }
            _ => {
                self.transfer = None;
                return Self::failure("Invalid clipboard response order; draft unchanged.");
            }
        }
        Effects::default()
    }

    /// Discards partial bytes only when a malformed frame belongs to this read.
    fn malformed_response(&mut self, matches_transfer: bool) -> Effects {
        if matches_transfer {
            self.transfer = None;
            Self::failure("Malformed clipboard response; draft unchanged.")
        } else {
            Effects::default()
        }
    }

    /// Admits one user gesture without mixing overlapping unidentified offers.
    fn open_offer(
        &mut self,
        fields: &HashMap<&str, &str>,
        now: Instant,
        upload_busy: bool,
    ) -> Effects {
        if self.busy() || upload_busy {
            if self
                .transfer
                .as_ref()
                .is_some_and(|transfer| transfer.id.is_none())
            {
                self.transfer = None;
                return Self::failure(
                    "Overlapping clipboard offers discarded; draft unchanged. Paste again.",
                );
            }
            return Self::failure("Paste busy; wait or press Ctrl-C before pasting again.");
        }
        let mut authority = String::new();
        if let Some(location) = fields.get("loc") {
            if *location != "primary" {
                return Self::failure("Unsupported clipboard location.");
            }
            authority.push_str(":loc=primary");
        }
        if let Some(password) = fields.get("pw") {
            if password.len() > 4096 || STANDARD.decode(password).is_err() {
                return Self::failure("Invalid clipboard paste grant.");
            }
            authority.push_str(":pw=");
            authority.push_str(password);
        }
        self.transfer = Some(Transfer {
            id: None,
            mime: ".".into(),
            authority,
            grant: fields.get("pw").map(|password| (*password).to_owned()),
            bytes: Vec::new(),
            opened: true,
            deadline: now + Duration::from_secs(10),
        });
        Effects::default()
    }

    /// Decodes each independently padded chunk before bounded concatenation.
    fn append_data(
        transfer: &mut Transfer,
        fields: &HashMap<&str, &str>,
        payload: &[u8],
    ) -> Result<(), &'static str> {
        let valid = fields
            .get("mime")
            .and_then(|mime| STANDARD.decode(mime).ok())
            .is_some_and(|mime| mime == transfer.mime.as_bytes());
        let decoded = (payload.len() <= 5464)
            .then(|| STANDARD.decode(payload))
            .transpose();
        let Ok(Some(decoded)) = decoded else {
            return Err("Invalid clipboard paste encoding; draft unchanged.");
        };
        if !valid || decoded.len() > MAX_CHUNK {
            return Err("Invalid clipboard MIME or chunk size; draft unchanged.");
        }
        let inventory = transfer.id.is_none();
        let limit = if inventory { 64 * 1024 } else { MAX_BYTES };
        if transfer.bytes.len() + decoded.len() > limit {
            return Err(if inventory {
                "Clipboard MIME inventory exceeds 64 KiB; draft unchanged."
            } else {
                "Clipboard paste exceeds 16 MiB; draft unchanged."
            });
        }
        transfer.bytes.extend(decoded);
        Ok(())
    }

    /// DONE either selects one offered MIME or releases complete content.
    fn complete(&mut self, transfer: Transfer, now: Instant) -> Effects {
        if transfer.id.is_none() {
            return self.request_content(transfer, now);
        }
        let content = if transfer.mime == FILES_MIME {
            match ClipboardFiles::parse(transfer.bytes.into()) {
                Ok(files) => PasteContent::Files(Arc::new(files)),
                Err(error) => return Self::failure(error),
            }
        } else if transfer.mime == "image/png" {
            PasteContent::Png(transfer.bytes.into())
        } else if TEXT_MIMES
            .iter()
            .any(|mime| transfer.mime.eq_ignore_ascii_case(mime))
        {
            let Ok(text) = String::from_utf8(transfer.bytes) else {
                return Self::failure("Clipboard text is not UTF-8; draft unchanged.");
            };
            PasteContent::Text(text.into())
        } else {
            PasteContent::Opaque {
                bytes: transfer.bytes.into(),
                mime_type: transfer
                    .mime
                    .split(';')
                    .next()
                    .expect("MIME essence")
                    .into(),
            }
        };
        Effects {
            content: Some(content),
            ..Effects::default()
        }
    }

    /// Prefers files/PNG/plaintext, otherwise requests opaque native bytes with
    /// the original gesture's authority. References/control metadata are not
    /// mistaken for file bodies.
    fn request_content(&mut self, transfer: Transfer, now: Instant) -> Effects {
        let Ok(inventory) = std::str::from_utf8(&transfer.bytes) else {
            return Self::failure("Invalid clipboard MIME inventory.");
        };
        let mimes: Vec<_> = inventory.split_ascii_whitespace().collect();
        let mime = [FILES_MIME, "image/png"]
            .into_iter()
            .find(|mime| mimes.contains(mime))
            .or_else(|| {
                TEXT_MIMES.into_iter().find_map(|preferred| {
                    mimes
                        .iter()
                        .copied()
                        .find(|mime| mime.eq_ignore_ascii_case(preferred))
                })
            })
            .or_else(|| mimes.iter().copied().find(|mime| opaque_mime(mime)));
        let Some(mime) = mime else {
            return Self::failure(
                "Clipboard offers only unsupported reference/control metadata. File URIs are not opened on this host.",
            );
        };
        self.serial += 1;
        let id = format!("tau-paste-{}-{}", self.identity, self.serial);
        let output = format!(
            "\x1b]5522;type=read:id={id}{}:name={};{}\x1b\\",
            transfer.authority,
            STANDARD.encode("Paste event"),
            STANDARD.encode(mime)
        )
        .into_bytes();
        self.transfer = Some(Transfer {
            id: Some(id),
            mime: mime.into(),
            authority: String::new(),
            grant: None,
            bytes: Vec::new(),
            opened: false,
            deadline: now + Duration::from_secs(15),
        });
        Effects {
            output,
            ..Effects::default()
        }
    }

    /// Produces a bounded diagnostic containing no terminal-supplied text.
    fn failure(message: &str) -> Effects {
        Effects {
            notice: Some(message.into()),
            ..Effects::default()
        }
    }
}

/// Recognizes unambiguous read ownership before validating frame syntax.
/// A duplicate that agrees on ownership is still a syntax error, not a stray
/// frame. Conflicting IDs or response types cannot identify this read.
fn matches_read(metadata: &[u8], id: Option<&str>) -> bool {
    let mut read = false;
    let mut has_id = false;
    for field in metadata.split(|&byte| byte == b':') {
        if let Some(kind) = field.strip_prefix(b"type=") {
            if kind != b"read" {
                return false;
            }
            read = true;
        } else if let Some(value) = field.strip_prefix(b"id=") {
            if id.map(str::as_bytes) != Some(value) {
                return false;
            }
            has_id = true;
        }
    }
    read && has_id == id.is_some()
}

/// Parses read metadata, rejecting malformed and duplicate fields.
fn read_fields(metadata: &[u8]) -> Option<HashMap<&str, &str>> {
    let mut fields = HashMap::new();
    for field in std::str::from_utf8(metadata).ok()?.split(':') {
        let (key, value) = field.split_once('=')?;
        if key.is_empty() || fields.insert(key, value).is_some() {
            return None;
        }
    }
    (fields.get("type") == Some(&"read") && fields.contains_key("status")).then_some(fields)
}

/// Identifies native payload media without granting authority to URI lists,
/// file-manager references, portal tokens, or selection-control metadata.
fn opaque_mime(mime: &str) -> bool {
    let essence = mime.split(';').next().unwrap_or_default();
    let normalized = essence.to_ascii_lowercase();
    !essence.is_empty()
        && super::clipboard_files::valid_mime(essence.as_bytes())
        && !normalized.starts_with("application/vnd.tau.files-")
        && !matches!(
            normalized.as_str(),
            "text/uri-list"
                | "x-special/gnome-copied-files"
                | "application/x-kde4-urilist"
                | "application/x-kde-urilist"
                | "application/x-kde-cutselection"
                | "application/vnd.portal.filetransfer"
                | "text/x-moz-url"
                | "text/x-moz-url-data"
                | "text/x-moz-url-desc"
                | "application/x-qt-windows-mime"
        )
}
