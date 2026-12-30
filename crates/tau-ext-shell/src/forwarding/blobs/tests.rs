use std::io::{self, BufWriter, Cursor, Read, Write};

use tau_client::{ExtensionBuilder, TauExtension, TauExtensionRunner};
use tau_proto::{
    BlobIdentity, BlobRequest, BlobSize, CborValue, Configure, ConfigurePurpose, ExtensionName,
    HarnessInputMessage, HarnessInputReader, HarnessOutputMessage, HarnessOutputWriter,
};

use super::*;

const TEST_TIMEOUT: Duration = Duration::from_secs(5);

struct TestExtension;

impl TauExtension for TestExtension {
    type State = ();

    fn name(&self) -> &'static str {
        "blob-relay-test"
    }

    fn register(self, _builder: &mut ExtensionBuilder<Self::State>) {}
}

struct GatedWriter {
    /// Wire output, buffered until the flush gate has opened.
    wire: BufWriter<UnixStream>,
    /// A request to block the next flush until the test releases it.
    gate: mpsc::Receiver<(mpsc::Sender<()>, mpsc::Receiver<()>)>,
}

impl Write for GatedWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.wire.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Ok((entered, release)) = self.gate.try_recv() {
            entered.send(()).expect("signal blocked transport");
            release
                .recv_timeout(TEST_TIMEOUT)
                .expect("release transport");
        }
        self.wire.flush()
    }
}

fn next_blob(reader: &mut HarnessInputReader<UnixStream>) -> BlobRequest {
    loop {
        if let HarnessInputMessage::BlobRequest(request) = reader
            .read_message()
            .expect("read upstream")
            .expect("frame")
        {
            return request;
        }
    }
}

#[test]
fn detached_queue_pressure_preserves_forwarded_upload_for_retry() {
    let mut config = HarnessOutputWriter::new(Vec::new());
    config
        .write_message(&HarnessOutputMessage::Configure(Configure {
            purpose: ConfigurePurpose::Runtime,
            blob_limits: Default::default(),
            harness_protocol_version: Some(tau_proto::PROTOCOL_VERSION),
            tool_prefix: None,
            instance_name: ExtensionName::parse("blob-relay-test").expect("name"),
            config: CborValue::Map(vec![]),
            state_dir: None,
            secrets: Default::default(),
            absent_optional_secrets: Default::default(),
            settings_files: Default::default(),
        }))
        .expect("configure frame");
    let (wire, upstream) = UnixStream::pair().expect("upstream pair");
    upstream
        .set_read_timeout(Some(TEST_TIMEOUT))
        .expect("upstream timeout");
    let mut upstream = HarnessInputReader::new(upstream);
    let (gate, gates) = mpsc::channel();
    let runtime = TauExtensionRunner::new(TestExtension)
        .start_manual_loop(
            Cursor::new(config.into_inner()),
            GatedWriter {
                wire: BufWriter::new(wire),
                gate: gates,
            },
            (),
        )
        .expect("start client");
    let handle = runtime.handle();
    let session = SessionId::parse("relay-test").expect("session id");
    let mut projection = Projection::default();
    projection.bind(session.clone());
    let path = projection
        .configure(&Output::client(handle.clone()), true)
        .expect("configure relay")
        .expect("relay path");
    let socket = UnixStream::connect(path).expect("connect to relay");
    let begin = thread::spawn({
        let socket = socket.try_clone().expect("clone for Begin");
        move || {
            Stream::new(&socket).call(&BlobOp::Begin {
                size: BlobSize::new(1).expect("size"),
                identity: BlobIdentity::metadata(None, None).expect("identity"),
            })
        }
    });
    let request = next_blob(&mut upstream);
    let upload: tau_proto::BlobUploadId = "retained".parse().expect("upload id");
    assert!(
        projection
            .route(BlobResult {
                request_id: request.request_id.clone(),
                result: Ok(BlobValue::Upload {
                    upload: upload.clone()
                }),
            })
            .is_none()
    );
    assert_eq!(
        begin.join().expect("Begin worker").expect("Begin reply"),
        Ok(BlobValue::Upload {
            upload: upload.clone()
        })
    );

    let (entered, blocked) = mpsc::channel();
    let (release, hold) = mpsc::channel();
    gate.send((entered, hold)).expect("arm flush gate");
    let client = BlobClient::new(handle);
    let fill = || client.start_request(session.clone(), BlobOp::Available);
    fill().expect("in-flight frame");
    blocked.recv_timeout(TEST_TIMEOUT).expect("writer in flush");
    let mut queued = 0;
    for _ in 0..=64 {
        match fill() {
            Ok(_) => queued += 1,
            Err(ClientError::Overloaded) => break,
            Err(error) => panic!("unexpected fill error: {error}"),
        }
    }
    assert_eq!(queued, 64, "saturate the detached FIFO");

    let stream = Stream::new(&socket);
    let write = BlobOp::Write {
        upload,
        offset: 0,
        bytes: vec![42],
    };
    assert_eq!(
        stream.call(&write).expect("Busy reply"),
        Err(BlobError::Busy)
    );
    release.send(()).expect("resume writer");
    for _ in 0..=queued {
        assert_eq!(next_blob(&mut upstream).op, BlobOp::Available);
    }
    let retry = thread::spawn({
        let socket = socket.try_clone().expect("clone for retry");
        let write = write.clone();
        move || Stream::new(&socket).call(&write)
    });
    let retried = next_blob(&mut upstream);
    assert_eq!(retried.op, write);
    assert_eq!(retried.expected_session_id, session);
    assert_ne!(retried.request_id, request.request_id);
    let written = BlobValue::Written { next_offset: 1 };
    assert!(
        projection
            .route(BlobResult {
                request_id: retried.request_id,
                result: Ok(written.clone()),
            })
            .is_none()
    );
    assert_eq!(
        retry.join().expect("retry worker").expect("retry reply"),
        Ok(written)
    );

    runtime.finish().expect("close upstream writer");
    assert_eq!(
        stream.call(&write).expect("closure reply"),
        Err(BlobError::Unavailable)
    );
    assert_eq!((&socket).read(&mut [0]).expect("relay closed"), 0);
}
