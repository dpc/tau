//! Transparent in-memory storage for completed transcript vectors.

use std::io::Cursor;
use std::sync::{Arc, LazyLock};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tau_proto::{ContextItem, ToolCallId, ToolResultItem, ToolResultStatus, ToolType};
use zstd::zstd_safe::CCtx;

use crate::{AgentEntry, AgentTree};

/// Immutable transcript payload. Cloning a cold tree shares the packed frame.
/// Borrowing the slice, comparing or serializing it synchronously restores
/// the original vector once for all clones. Call facts stay available without
/// doing that work during journal admission and branch scans.
#[derive(Clone, Debug)]
pub struct RetainedItems<T>(Storage<T>);

#[derive(Clone, Debug)]
enum Storage<T> {
    Live(Vec<T>),
    Archived(Arc<Archive<T>>),
}

#[derive(Debug)]
struct Archive<T> {
    /// The initializer owns the frame, dropping it on first materialization.
    items: LazyLock<Vec<T>, Box<dyn FnOnce() -> Vec<T> + Send + Sync>>,
    /// Exact branch and declaration queries must not require payload access.
    calls: Box<[Call]>,
    /// Exact harness preflight projection for packed tool aggregates.
    needs_notice: bool,
}

/// Only archived vectors pay for a side index. Live vectors lend these
/// facts directly during validation, without any new fold allocations.
#[derive(Debug)]
struct Call {
    /// Position in the original vector, including non-call entries.
    index: usize,
    /// Exact provider display identity.
    id: ToolCallId,
    /// Tool kind for an exec declaration only.
    exec: Option<ToolType>,
    /// Cancelled results suppress foreground continuation.
    cancelled: bool,
}

/// Read-only facts for tool membership and continuation checks.
#[derive(Clone, Copy)]
pub(crate) struct CallRef<'a> {
    pub index: usize,
    pub id: &'a ToolCallId,
    pub exec: Option<ToolType>,
    pub cancelled: bool,
}

impl RetainedItems<ToolResultItem> {
    /// Return the cached harness provenance-notice decision, if archived.
    /// The harness owns this predicate both here and for live aggregates.
    #[must_use]
    pub fn packed_provenance_notice(&self) -> Option<bool> {
        match &self.0 {
            Storage::Archived(archive) => Some(archive.needs_notice),
            Storage::Live(_) => None,
        }
    }
}

impl<T> From<Vec<T>> for RetainedItems<T> {
    fn from(items: Vec<T>) -> Self {
        Self(Storage::Live(items))
    }
}

impl<T> RetainedItems<T> {
    /// Iterate over all items, restoring a packed vector on first use.
    pub fn iter(&self) -> std::slice::Iter<'_, T> {
        self.as_slice().iter()
    }

    /// Borrow all items, restoring a packed vector on first use.
    #[must_use]
    pub fn as_slice(&self) -> &[T] {
        match &self.0 {
            Storage::Live(items) => items,
            Storage::Archived(a) => &a.items,
        }
    }
}

impl<T: PartialEq> PartialEq for RetainedItems<T> {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl<T: Serialize> Serialize for RetainedItems<T> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.as_slice().serialize(serializer)
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for RetainedItems<T> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Vec::deserialize(d).map(Self::from)
    }
}

pub(crate) trait TranscriptItem {
    /// Some serializers parse an opaque sidecar before writing any bytes.
    fn opaque_bytes(&self) -> usize {
        0
    }

    fn call(&self, index: usize) -> Option<CallRef<'_>>;
}

impl TranscriptItem for ContextItem {
    fn opaque_bytes(&self) -> usize {
        match self {
            Self::Reasoning(item) | Self::UnknownProviderItem(item) | Self::Compaction(item) => {
                item.raw_json().len()
            }
            _ => 0,
        }
    }

    fn call(&self, index: usize) -> Option<CallRef<'_>> {
        let Self::ToolCall(call) = self else {
            return None;
        };
        Some(CallRef {
            index,
            id: &call.call_id,
            exec: (call.name.as_str() == "exec").then_some(call.tool_type),
            cancelled: false,
        })
    }
}

impl TranscriptItem for ToolResultItem {
    fn call(&self, index: usize) -> Option<CallRef<'_>> {
        Some(CallRef {
            index,
            id: &self.call_id,
            exec: None,
            cancelled: matches!(self.status, ToolResultStatus::Cancelled { .. }),
        })
    }
}

impl<T> RetainedItems<T> {
    /// Whether this payload is still held as compressed bytes.
    #[must_use]
    pub fn is_packed(&self) -> bool {
        matches!(&self.0, Storage::Archived(a) if LazyLock::get(&a.items).is_none())
    }

    pub(crate) fn call_at(&self, index: usize) -> Option<CallRef<'_>>
    where
        T: TranscriptItem,
    {
        match &self.0 {
            Storage::Live(items) => items.get(index)?.call(index),
            Storage::Archived(_) => self.calls().find(|call| call.index == index),
        }
    }

    pub(crate) fn calls(&self) -> impl Iterator<Item = CallRef<'_>>
    where
        T: TranscriptItem,
    {
        let (items, calls): (&[T], &[Call]) = match &self.0 {
            Storage::Live(items) => (items, &[]),
            Storage::Archived(a) => (&[], &a.calls),
        };
        items
            .iter()
            .enumerate()
            .filter_map(|(i, item)| item.call(i))
            .chain(calls.iter().map(|call| CallRef {
                index: call.index,
                id: &call.id,
                exec: call.exec,
                cancelled: call.cancelled,
            }))
    }
}

// Limit each maintenance slice even when a single aggregate includes large
// binary media. No codec workspace stays resident between slices.
const SLICE: usize = 256 * 1024;

#[derive(Default)]
struct Batch {
    /// Reused zstd context, allocated only for eligible vectors.
    encoder: Option<CCtx<'static>>,
    /// Fixed upper bound for one serialized vector.
    buffer: Vec<u8>,
    /// Total CBOR encoded so far in the slice.
    used: usize,
}

impl Batch {
    fn pack<T: TranscriptItem + Clone + Serialize + DeserializeOwned + PartialEq + 'static>(
        &mut self,
        payload: &mut RetainedItems<T>,
        provenance: fn(&[T]) -> bool,
    ) {
        if payload.is_packed() {
            return;
        }
        // Bound even pre-write work in ContextItem's opaque JSON validation.
        if payload.as_slice().len() > 4096
            || payload
                .as_slice()
                .iter()
                .map(T::opaque_bytes)
                .sum::<usize>()
                > SLICE
        {
            self.used = SLICE;
            return;
        }
        self.buffer.resize(SLICE, 0);
        let mut writer = Cursor::new(self.buffer.as_mut_slice());
        if tau_proto::encode_message(&mut writer, &payload.as_slice()).is_err() {
            self.used = SLICE;
            return;
        }
        let len = writer.position() as usize;
        self.used += len;
        if len < 4096 {
            return;
        }
        let mut bytes = Vec::with_capacity(len * 85 / 100);
        let Some(size) = self
            .encoder
            .get_or_insert_with(CCtx::default)
            .compress(&mut bytes, &self.buffer[..len], 1)
            .ok()
        else {
            return;
        };
        let calls: Box<[_]> = payload
            .calls()
            .map(|c| Call {
                index: c.index,
                id: c.id.clone(),
                exec: c.exec,
                cancelled: c.cancelled,
            })
            .collect();
        let overhead = std::mem::size_of::<Archive<T>>()
            + calls
                .iter()
                .map(|c| std::mem::size_of::<Call>() + c.id.as_str().len())
                .sum::<usize>();
        if size + overhead > len * 85 / 100 {
            return;
        }
        // Some opaque/typed values have custom serializers. Require an exact
        // round trip before giving up the only authoritative typed copy.
        if tau_proto::decode_message_from_slice::<Vec<T>>(&self.buffer[..len])
            .as_ref()
            .ok()
            .map(Vec::as_slice)
            != Some(payload.as_slice())
        {
            return;
        }
        let frame = bytes.into_boxed_slice();
        let restore = move || {
            let raw =
                zstd::bulk::decompress(&frame, len).expect("corrupt in-memory transcript frame");
            assert_eq!(raw.len(), len, "wrong in-memory transcript length");
            // Match the fold's tight clone: serde's nested containers retain
            // significant spare capacity, particularly one-item vectors.
            tau_proto::decode_message_from_slice::<Vec<T>>(&raw)
                .expect("invalid in-memory transcript payload")
                .clone()
        };
        payload.0 = Storage::Archived(Arc::new(Archive {
            items: LazyLock::new(Box::new(restore)),
            calls,
            needs_notice: provenance(payload.as_slice()),
        }));
    }
}

impl AgentTree {
    /// Pack one bounded slice. The caller checks runtime quiescence before
    /// each slice and supplies the same tool provenance predicate as prompt
    /// preflight. Returns the next offset, or None at end or for an open round.
    pub fn pack_idle_slice(
        &mut self,
        start: usize,
        provenance: fn(&[ToolResultItem]) -> bool,
    ) -> Option<usize> {
        if self.has_open_foreground_tool_round() {
            return None;
        }
        let mut batch = Batch::default();
        let mut next = start;
        for index in (start..self.nodes.len()).take(64) {
            let node = &mut self.nodes[index];
            match &mut node.entry {
                AgentEntry::ToolResults { items } => batch.pack(items, provenance),
                AgentEntry::AssistantResponse { output_items, .. } => {
                    batch.pack(output_items, |_| false)
                }
                _ => {}
            }
            next += 1;
            if batch.used >= SLICE {
                break;
            }
        }
        (next < self.nodes.len()).then_some(next)
    }
}
