use std::io::Write;
use std::sync::mpsc;
use std::time::Duration;

use super::*;

#[test]
fn attachment_open_checks_local_owner_before_sending_broker_identity() {
    let (sender, receiver) = crate::writer_thread::writer_channel();
    let hub = &receiver.sockets;
    {
        let mut state = hub.state.lock().expect("socket lock");
        state.ready = true;
        state.active = true;
        state.probing = true;
        state.serial = 1;
        state.slots.insert(1, Slot::default());
    }
    let attachment = Attachment(
        Endpoint {
            client: Sockets(ClientHandle::new(sender)),
            id: 1,
            identity: 42,
        },
        false,
    );
    let stream = std::thread::scope(|scope| {
        let worker = scope.spawn(|| attachment.open());
        let deadline = Instant::now() + Duration::from_secs(5);
        let request = loop {
            if let Some(request) = hub.pop() {
                break request;
            }
            assert!(!worker.is_finished() && Instant::now() < deadline);
            std::thread::yield_now();
        };
        assert_eq!(request.op, Op::Open { attachment: 42 });
        hub.deliver(Delivery {
            endpoint: request.endpoint,
            notice: Notice::Ready(99),
        });
        worker.join().expect("worker").expect("live open")
    });
    attachment.close();
    assert_eq!(hub.pop().expect("close").op, Op::Close);
    assert!(matches!(attachment.open(), Err(e) if e.kind() == ErrorKind::ConnectionReset));
    assert!(hub.pop().is_none());
    drop(stream);
}

/// Local write shutdown interrupts a clone waiting for credit without peer
/// activity.
#[test]
fn shutdown_write_wakes_writer_waiting_for_credit() {
    let (sender, receiver) = crate::writer_thread::writer_channel();
    let hub = &receiver.sockets;
    hub.state
        .lock()
        .expect("socket lock")
        .slots
        .insert(1, Slot::default());
    hub.deliver(Delivery {
        endpoint: 1,
        notice: Notice::Ready(42),
    });
    let mut writer = Stream(Arc::new(Endpoint {
        client: Sockets(ClientHandle::new(sender)),
        id: 1,
        identity: 42,
    }));
    let stream = writer.clone();
    writer.write_all(b"first").expect("spend initial credit");

    let (parking, parked) = mpsc::channel();
    hub.state.lock().expect("socket lock").before_endpoint_wait = Some(parking);
    let (result_tx, result_rx) = mpsc::channel();
    let worker = std::thread::spawn(move || result_tx.send(writer.write(b"second")));
    let budget = Duration::from_secs(5);
    let result = parked.recv_timeout(budget).map(|()| {
        // The writer still holds the state lock when it signals. Shutdown can
        // take the lock only after the writer enters the condvar wait.
        let shutdown = stream.shutdown_write();
        (shutdown, result_rx.recv_timeout(budget))
    });
    if !matches!(result, Ok((Ok(()), Ok(_)))) {
        // Release the worker before reporting a missed wake as a test failure.
        hub.shutdown();
    }
    worker.join().expect("writer worker").expect("send result");
    let (shutdown, written) = result.expect("writer entered credit wait");
    shutdown.expect("queue local FIN");
    assert_eq!(
        written
            .expect("write woke without peer activity")
            .expect_err("write failed after shutdown")
            .kind(),
        ErrorKind::BrokenPipe
    );
    assert_eq!(
        hub.pop().expect("first data").op,
        Op::Stream(Frame::Data(b"first".to_vec()))
    );
    assert_eq!(hub.pop().expect("local FIN").op, Op::Stream(Frame::Fin));
    assert!(hub.pop().is_none());
}
