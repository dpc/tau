use std::io::{self, Write};

use tau_proto::{EncodeError, HarnessInputMessage, NoticeLevel};

use crate::writer_thread::{run_writer, writer_channel};
use crate::{ClientError, ClientHandle, ClientResult};

#[derive(Clone, Copy)]
enum Failure {
    Write,
    Flush,
}

#[derive(Debug)]
struct LostTransport;

impl std::fmt::Display for LostTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("test transport lost")
    }
}

impl std::error::Error for LostTransport {}

impl Write for Failure {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        match self {
            Self::Write => Err(io::Error::new(io::ErrorKind::BrokenPipe, LostTransport)),
            Self::Flush => Ok(bytes.len()),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Err(io::Error::new(io::ErrorKind::BrokenPipe, LostTransport))
    }
}

fn error_source(failure: Failure, error: &ClientError) -> &io::Error {
    match (failure, error) {
        (Failure::Write, ClientError::Encode(EncodeError::Io(error)))
        | (Failure::Flush, ClientError::Io(error)) => error,
        (_, error) => panic!("unexpected writer failure: {error:?}"),
    }
}

fn check_failure(failure: Failure, command: impl FnOnce(&ClientHandle) -> ClientResult<()>) {
    let (sender, receiver) = writer_channel();
    let handle = ClientHandle::new(sender);
    let writer = std::thread::spawn(move || run_writer(failure, receiver));
    let ack = command(&handle).expect_err("the transport failed");
    let ack = error_source(failure, &ack);
    assert_eq!(ack.kind(), io::ErrorKind::BrokenPipe);
    assert!(
        ack.get_ref()
            .is_some_and(|source| source.is::<LostTransport>())
    );

    // Termination must not depend on closing the caller's handle first.
    let exit = writer
        .join()
        .expect("writer join")
        .expect_err("writer exit");
    let exit = error_source(failure, &exit);
    assert_eq!(exit.kind(), ack.kind());
    assert_eq!(exit.to_string(), ack.to_string());
    assert!(matches!(handle.shutdown(), Err(ClientError::WriterClosed)));
}

fn notice() -> HarnessInputMessage {
    HarnessInputMessage::ExtensionNoticeRequest(tau_proto::ExtensionNoticeRequest {
        level: NoticeLevel::Info,
        message: "test write".into(),
    })
}

#[test]
fn writer_acknowledgements_preserve_transport_failures() {
    for failure in [Failure::Write, Failure::Flush] {
        check_failure(failure, |handle| {
            handle.finish_startup()?;
            handle.send(notice())
        });
        check_failure(failure, |handle| handle.send_ready(None));
        check_failure(failure, |handle| {
            handle.finish_startup()?;
            handle.send_after_detached(notice())
        });
    }
    check_failure(Failure::Flush, ClientHandle::shutdown);
}
