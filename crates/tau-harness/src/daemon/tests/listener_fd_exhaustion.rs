use super::*;

const EVENT_TIMEOUT: Duration = Duration::from_secs(3);

#[test]
fn listener_forwarder_retries_after_emfile() {
    let output = path_std_process_Command::new(std::env::current_exe().expect("test executable"))
        .args([
            "--ignored",
            "--exact",
            "daemon::tests::listener_fd_exhaustion::listener_forwarder_emfile_child",
        ])
        .output()
        .expect("run isolated descriptor limit test");
    assert!(
        output.status.success(),
        "descriptor limit test failed ({}):\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
#[ignore = "run only through the isolated parent regression"]
fn listener_forwarder_emfile_child() {
    // Bound the subprocess even if the forwarder's cleanup gets stuck on panic.
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(15));
        eprintln!("descriptor limit test timed out");
        std::process::exit(1);
    });

    let temp = TempDir::new().expect("tempdir");
    cap_descriptor_limit();
    assert_accept_recovers(&temp.path().join("recover.sock"));
    assert_drop_interrupts_retry(&temp.path().join("shutdown.sock"));
}

fn assert_accept_recovers(path: &Path) {
    let ExhaustedListener {
        forwarder,
        clients,
        waits,
        mut held,
        mut client,
    } = ExhaustedListener::start(path, ListenerForwarder::FD_RETRY_DELAY_MS);
    let first_retry = next_fd_retry(&waits);
    let second_retry = next_fd_retry(&waits);
    assert!(
        second_retry.duration_since(first_retry) >= Duration::from_millis(200),
        "a readable listener should not skip the retry delay"
    );

    drop(held.pop().expect("one descriptor for accept"));
    let HarnessEvent::NewClient(mut accepted) = clients
        .recv_timeout(EVENT_TIMEOUT)
        .expect("accept queued client once a descriptor is available")
    else {
        panic!("expected a forwarded client");
    };
    client.write_all(b"A").expect("send on queued client");
    accepted
        .set_read_timeout(Some(EVENT_TIMEOUT))
        .expect("set read timeout");
    let mut received = [0];
    accepted
        .read_exact(&mut received)
        .expect("read forwarded client");
    assert_eq!(received, *b"A");
    drop_forwarder_with_timeout(forwarder);
}

fn assert_drop_interrupts_retry(path: &Path) {
    // A retry interval much longer than the drop helper's one-second timeout
    // distinguishes a wake from waiting out the retry delay.
    let ExhaustedListener {
        forwarder,
        clients,
        waits,
        held: _held,
        client: _client,
    } = ExhaustedListener::start(path, 10_000);
    next_fd_retry(&waits);
    drop_forwarder_with_timeout(forwarder);
    assert!(matches!(
        clients.try_recv(),
        Err(mpsc::TryRecvError::Disconnected)
    ));
}

struct ExhaustedListener {
    // Accept thread under test.
    forwarder: ListenerForwarder,
    // Forwarded connections.
    clients: mpsc::Receiver<HarnessEvent>,
    // Readiness and retry observations.
    waits: mpsc::Receiver<(ListenerForwarderWait, Instant)>,
    // Filler files that consume all spare descriptors.
    held: Vec<fs::File>,
    // Queued client that brought the process to its descriptor limit.
    client: UnixStream,
}

impl ExhaustedListener {
    fn start(path: &Path, retry_delay_ms: i32) -> Self {
        let listener = UnixListener::bind(path).expect("bind listener");
        let (tx, clients) = mpsc::channel();
        let (wait_tx, waits) = mpsc::channel();
        let forwarder = ListenerForwarder::spawn_for_test(listener, tx, wait_tx, retry_delay_ms)
            .expect("spawn listener forwarder");
        // Free one slot while the listener has no queued clients. Connect
        // allocates it before making the listener readable.
        let mut held = fill_descriptor_table();
        drop(held.pop().expect("one descriptor for the client"));
        let client = UnixStream::connect(path).expect("queue client at descriptor limit");
        Self {
            forwarder,
            clients,
            waits,
            held,
            client,
        }
    }
}

#[allow(unsafe_code)]
fn cap_descriptor_limit() {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid writable rlimit.
    assert_eq!(
        unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) },
        0
    );
    limit.rlim_cur = limit.rlim_cur.min(64);
    // SAFETY: `limit` is initialized and the new soft limit is no higher than
    // the existing hard limit. Only the isolated subprocess is affected.
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
}

fn fill_descriptor_table() -> Vec<fs::File> {
    let mut held = Vec::new();
    loop {
        match fs::File::open("/dev/null") {
            Ok(file) => held.push(file),
            Err(error) => {
                assert_eq!(error.raw_os_error(), Some(libc::EMFILE));
                return held;
            }
        }
    }
}

fn next_fd_retry(waits: &mpsc::Receiver<(ListenerForwarderWait, Instant)>) -> Instant {
    let deadline = Instant::now() + EVENT_TIMEOUT;
    loop {
        let (kind, started) = waits
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("forwarder should observe descriptor exhaustion");
        if matches!(kind, ListenerForwarderWait::FdRetry) {
            return started;
        }
    }
}
