use std::io::BufReader;
use std::os::unix::net::UnixStream;
use std::sync::{Mutex, mpsc};

use tau_proto::{BlobDescriptor, BlobOp, BlobRequest, BlobValue, HarnessInputMessage};

use super::*;
use crate::chat::{UiIoMeter, UiWriter};

/// One bounded fake peer plus the original fixture, without a second UI
/// admission or filesystem access to a real blob store.
struct Fixture {
    /// UI controller receiving correlated replies.
    edit: BlobEdit,
    /// Already-admitted protocol stream read by the fixture peer.
    reader: tau_proto::HarnessInputReader<BufReader<UnixStream>>,
    /// Exact immutable source bytes.
    original: Vec<u8>,
    /// Metadata-bound source descriptor.
    descriptor: BlobDescriptor,
}

impl Fixture {
    /// Creates binary source data with a deliberately traversal-shaped
    /// filename.
    fn new() -> Self {
        let (ui, peer) = UnixStream::pair().expect("test socket pair");
        peer.set_read_timeout(Some(Duration::from_secs(3)))
            .expect("bounded fixture reads");
        let writer = Arc::new(Mutex::new(UiWriter::new(ui, UiIoMeter::default())));
        let original = b"original\0\xff\r\n".to_vec();
        let identity = BlobIdentity::metadata(
            Some("../../two words.bin".to_owned()),
            Some("application/octet-stream".to_owned()),
        )
        .expect("bounded metadata");
        let descriptor = BlobDescriptor::from_bytes(&original, identity).expect("bounded source");
        Self {
            edit: BlobEdit::new(writer, "session".parse().expect("session ID")),
            reader: tau_proto::HarnessInputReader::new(BufReader::new(peer)),
            original,
            descriptor,
        }
    }

    /// Reads the next operation, proving that transfers stay directed.
    fn request(&mut self) -> BlobRequest {
        match self.reader.read_message().expect("read fixture request") {
            Some(HarnessInputMessage::BlobRequest(request)) => request,
            _ => panic!("expected directed blob request"),
        }
    }

    /// Delivers the exact correlation without using the renderer transcript.
    fn reply(&self, request: BlobRequest, value: BlobValue) {
        assert!(
            self.edit
                .deliver(BlobResult {
                    request_id: request.request_id,
                    result: Ok(value),
                })
                .is_none()
        );
    }

    /// Completes verified download, including the mandatory Close
    /// acknowledgment.
    fn download(&mut self) {
        let open = self.request();
        assert!(matches!(&open.op, BlobOp::Open { key } if key == &self.descriptor.key));
        self.reply(
            open,
            BlobValue::Opened {
                read: "fixture-read".parse().expect("read ID"),
                descriptor: self.descriptor.clone(),
            },
        );
        let read = self.request();
        assert!(matches!(read.op, BlobOp::Read { .. }));
        self.reply(
            read,
            BlobValue::Chunk {
                offset: 0,
                bytes: self.original.clone(),
                eof: true,
            },
        );
        let close = self.request();
        assert!(matches!(close.op, BlobOp::Close { .. }));
        self.reply(close, BlobValue::Done);
    }

    /// Accepts a new upload only with unchanged metadata and exact edited
    /// bytes.
    fn upload(&mut self, modified: &[u8]) -> BlobDescriptor {
        let begin = self.request();
        assert!(matches!(
            &begin.op,
            BlobOp::Begin { size, identity }
                if size.get() == modified.len() as u64 && identity == &self.descriptor.identity
        ));
        self.reply(
            begin,
            BlobValue::Upload {
                upload: "fixture-upload".parse().expect("upload ID"),
            },
        );
        let write = self.request();
        assert!(matches!(&write.op, BlobOp::Write { offset: 0, bytes, .. } if bytes == modified));
        self.reply(
            write,
            BlobValue::Written {
                next_offset: modified.len() as u64,
            },
        );
        let finalize = self.request();
        assert!(matches!(finalize.op, BlobOp::Finalize { .. }));
        assert!(
            self.edit
                .deliver(BlobResult {
                    request_id: finalize.request_id.clone(),
                    result: Err(tau_proto::BlobError::Busy),
                })
                .is_none()
        );
        let retry = self.request();
        assert_ne!(retry.request_id, finalize.request_id);
        assert_eq!(retry.op, finalize.op);
        let descriptor = BlobDescriptor::from_bytes(modified, self.descriptor.identity.clone())
            .expect("bounded edited descriptor");
        self.reply(retry, BlobValue::Descriptor(descriptor.clone()));
        descriptor
    }
}

/// Editing exact binary bytes publishes a separate verified identity, preserves
/// declared metadata, contains filename traversal, and cleans the private copy.
#[test]
fn modified_blob_publishes_new_reference_without_changing_original() {
    let mut fixture = Fixture::new();
    let edit = fixture.edit.clone();
    let reference = tau_proto::blob_reference(&fixture.descriptor.key);
    let original = fixture.original.clone();
    let modified = b"new content\0\xff\n";
    let (path_tx, path_rx) = mpsc::sync_channel(1);
    let worker = std::thread::spawn(move || {
        edit.edit(&reference, |path| {
            assert_eq!(std::fs::read(path).expect("read local copy"), original);
            assert_eq!(path.file_name().expect("basename"), "two words.bin");
            path_tx.send(path.to_owned()).expect("send path");
            std::fs::write(path, modified).expect("edit copy");
            Ok(true)
        })
    });
    fixture.download();
    let descriptor = fixture.upload(modified);
    assert_ne!(descriptor.key, fixture.descriptor.key);
    let result = worker.join().expect("worker").expect("edit");
    assert_eq!(
        result,
        format!("Edited blob: {}", tau_proto::blob_uri(&descriptor.key))
    );
    assert_eq!(fixture.original, b"original\0\xff\r\n");
    let path = path_rx.recv().expect("copy path");
    assert!(!path.parent().expect("private directory").exists());
}

/// A successful no-op or a nonzero editor exit never starts an upload, even if
/// an unsuccessful editor wrote changed bytes before exiting.
#[test]
fn unchanged_and_cancelled_edits_do_not_upload() {
    for cancelled in [false, true] {
        let mut fixture = Fixture::new();
        let edit = fixture.edit.clone();
        let key = fixture.descriptor.key.clone();
        let worker = std::thread::spawn(move || {
            edit.edit(key.as_str(), |path| {
                if cancelled {
                    std::fs::write(path, b"must not publish").expect("edit then cancel");
                }
                Ok(!cancelled)
            })
        });
        fixture.download();
        let result = worker.join().expect("worker").expect("edit");
        assert!(result.contains(if cancelled { "cancelled" } else { "unchanged" }));
        assert!(result.contains("no new blob"));
        // A short nonblocking read proves no Begin was emitted.
        let mut peer = fixture.reader.into_inner().into_inner();
        peer.set_nonblocking(true).expect("nonblocking peer");
        assert_eq!(
            peer.read(&mut [0]).expect_err("no upload").kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
}

/// Failed publication preserves edited work locally and never reports a new
/// blob reference from an unverified or rejected result.
#[test]
fn failed_upload_retains_local_edit_for_recovery() {
    let mut fixture = Fixture::new();
    let edit = fixture.edit.clone();
    let key = fixture.descriptor.key.clone();
    let (path_tx, path_rx) = mpsc::sync_channel(1);
    let worker = std::thread::spawn(move || {
        edit.edit(key.as_str(), |path| {
            path_tx.send(path.to_owned()).expect("send path");
            std::fs::write(path, b"recover these edits").expect("edit");
            Ok(true)
        })
    });
    fixture.download();
    let begin = fixture.request();
    assert!(matches!(begin.op, BlobOp::Begin { .. }));
    assert!(
        fixture
            .edit
            .deliver(BlobResult {
                request_id: begin.request_id,
                result: Err(tau_proto::BlobError::Unavailable),
            })
            .is_none()
    );
    let error = worker.join().expect("worker").expect_err("upload rejected");
    let path = path_rx.recv().expect("copy path");
    assert!(
        error
            .to_string()
            .ends_with(&format!("edited file retained at {}", path.display()))
    );
    assert!(!error.to_string().contains("tau-blob:"));
    assert_eq!(
        std::fs::read(&path).expect("retained"),
        b"recover these edits"
    );
    std::fs::remove_dir_all(path.parent().expect("private directory"))
        .expect("cleanup retained edit");
}
