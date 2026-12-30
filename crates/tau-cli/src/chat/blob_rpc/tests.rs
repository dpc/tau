use std::io::Read as _;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::time::Duration;

use super::*;
use crate::chat::{UiIoMeter, UiWriter};

/// A queued Finalize must not start publication after its authority expires.
#[test]
fn writer_contention_rechecks_stop_and_deadline() {
    for stop in [true, false] {
        let (ui, mut peer) = UnixStream::pair().expect("socket pair");
        let writer = Arc::new(Mutex::new(UiWriter::new(ui, UiIoMeter::default())));
        let rpc = Arc::new(Rpc::new(
            writer.clone(),
            "session".parse().expect("session ID"),
        ));
        let hold = writer.lock().expect("hold writer");
        let worker_rpc = rpc.clone();
        let deadline = Instant::now() + Duration::from_secs(1);
        let worker = std::thread::spawn(move || {
            worker_rpc.request(
                BlobOp::Finalize {
                    upload: "queued".parse().expect("upload ID"),
                },
                deadline,
                &mut RetryBackoff::default(),
                || true,
            )
        });
        while rpc.expected.lock().expect("correlation").is_none() {
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        let expected = if stop {
            rpc.stop();
            "Blob request cancelled"
        } else {
            std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
            "Blob request timed out"
        };
        drop(hold);
        assert_eq!(worker.join().expect("worker"), Err(expected));
        peer.set_nonblocking(true).expect("nonblocking peer");
        assert_eq!(
            peer.read(&mut [0]).expect_err("no publication").kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
}

/// A Busy refusal retires its ID before the interruptible wait. Neither
/// cancellation nor the original deadline permits a second publication.
#[test]
fn busy_wait_is_revocable_and_preserves_deadline() {
    use std::io::BufReader;

    for cancel in [true, false] {
        let (ui, peer) = UnixStream::pair().expect("socket pair");
        peer.set_read_timeout(Some(Duration::from_secs(2)))
            .expect("bounded read");
        let writer = Arc::new(Mutex::new(UiWriter::new(ui, UiIoMeter::default())));
        let rpc = Arc::new(Rpc::new(writer, "session".parse().expect("session ID")));
        let worker_rpc = rpc.clone();
        let mut reader = tau_proto::HarnessInputReader::new(BufReader::new(peer));
        let live = Arc::new(AtomicBool::new(true));
        let worker_live = live.clone();
        let worker = std::thread::spawn(move || {
            // Leave the last (800 ms) delay for this operation.
            let mut budget = RetryBackoff::default();
            for _ in 0..5 {
                budget.next_delay().expect("retry budget");
            }
            let timeout = Duration::from_millis(if cancel { 3000 } else { 300 });
            worker_rpc.request(
                BlobOp::Finalize {
                    upload: "busy".parse().expect("upload ID"),
                },
                Instant::now() + timeout,
                &mut budget,
                || worker_live.load(Ordering::Acquire),
            )
        });
        let Some(HarnessInputMessage::BlobRequest(frame)) =
            reader.read_message().expect("read frame")
        else {
            panic!("expected finalize")
        };
        let busy = BlobResult {
            request_id: frame.request_id,
            result: Err(BlobError::Busy),
        };
        let started = Instant::now();
        assert!(rpc.deliver(busy.clone()).is_none());
        if cancel {
            let limit = Instant::now() + Duration::from_secs(1);
            while rpc.expected.lock().expect("correlation").is_some() {
                assert!(Instant::now() < limit);
                std::thread::yield_now();
            }
            assert!(rpc.deliver(busy).is_some());
            live.store(false, Ordering::Release);
            let _ = rpc.wake.try_send(());
            assert_eq!(
                worker.join().expect("worker"),
                Err("Blob request cancelled")
            );
        } else {
            assert_eq!(
                worker.join().expect("worker"),
                Err("Blob request timed out")
            );
        }
        assert!(started.elapsed() < Duration::from_millis(700));
        let mut peer = reader.into_inner().into_inner();
        peer.set_nonblocking(true).expect("nonblocking peer");
        assert_eq!(
            peer.read(&mut [0]).expect_err("no publication").kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
}
