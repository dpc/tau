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
