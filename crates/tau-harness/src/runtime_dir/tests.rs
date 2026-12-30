use std::fs::Permissions;
use std::io::{BufReader, BufWriter};
use std::os::unix::net::UnixListener;
use std::sync::{Arc, Barrier};
use std::thread::JoinHandle;

use tempfile::TempDir;

use super::*;

fn session(value: &str) -> tau_proto::SessionId {
    tau_proto::SessionId::parse(value).expect("valid test session")
}

fn bounded_runtime_root() -> TempDir {
    const SOCKET_SUFFIX_BYTES: usize = 1 + 3 + 1 + 9 + 1 + 7 + 1 + 64 + 5;
    let configured = tempfile::env::temp_dir();
    for parent in [
        Path::new("/tmp"),
        Path::new("/dev/shm"),
        configured.parent().unwrap_or(configured.as_path()),
    ] {
        if let Ok(root) = tempfile::Builder::new().prefix("t").tempdir_in(parent)
            && root.path().as_os_str().as_encoded_bytes().len() + SOCKET_SUFFIX_BYTES <= 107
        {
            return root;
        }
    }
    panic!("no bounded runtime root");
}

fn wait_for_target_capture_jobs_to_drain(timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while ACTIVE_TARGET_CAPTURE_JOBS.load(Ordering::Acquire) != 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Resets the target-capture delay hook and drains detached capture work even
/// when a delay regression unwinds before its explicit cleanup.
struct TargetCaptureDelayCleanup;

impl Drop for TargetCaptureDelayCleanup {
    fn drop(&mut self) {
        TEST_TARGET_CAPTURE_DELAY_MS.store(0, Ordering::Release);
        wait_for_target_capture_jobs_to_drain(Duration::from_secs(3));
        TEST_TARGET_CAPTURE_DELAY_STARTED.store(0, Ordering::Release);
    }
}

fn spawn_peer_daemon(
    root: &TempDir,
    session_id: &str,
    available: Option<bool>,
) -> (SessionClaim, JoinHandle<()>) {
    let id = session(session_id);
    let mut claim = claim_session(root.path(), &id).expect("claim peer session");
    claim.reclaim_stale_socket().expect("reclaim peer socket");
    let listener = UnixListener::bind(claim.socket_path()).expect("bind peer socket");
    claim.publish(true).expect("publish peer claim");
    let thread = std::thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept peer probe");
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .expect("peer read timeout");
        stream
            .set_write_timeout(Some(Duration::from_secs(3)))
            .expect("peer write timeout");
        let reader_stream = stream.try_clone().expect("clone peer stream");
        let mut reader = tau_proto::HarnessInputReader::new(BufReader::new(reader_stream));
        let mut writer = tau_proto::HarnessOutputWriter::new(BufWriter::new(stream));
        match reader.read_message().expect("read peer hello") {
            Some(tau_proto::HarnessInputMessage::Hello(hello))
                if hello.expected_session_id.as_ref() == Some(&id) => {}
            other => panic!("expected exact peer hello, got {other:?}"),
        }
        writer
            .write_message(&tau_proto::HarnessOutputMessage::SessionAccepted(
                tau_proto::SessionAccepted {
                    session_id: id.clone(),
                    harness_protocol_version: Some(tau_proto::PROTOCOL_VERSION),
                },
            ))
            .expect("write peer acceptance");
        writer.flush().expect("flush peer acceptance");
        let request = match reader.read_message().expect("read peer request") {
            Some(tau_proto::HarnessInputMessage::PeerSessionProbe(request)) => request,
            other => panic!("expected peer probe, got {other:?}"),
        };
        writer
            .write_message(&tau_proto::HarnessOutputMessage::PeerSessionProbeResult(
                tau_proto::PeerSessionProbeResult {
                    request_id: request.request_id,
                    available: available.unwrap_or(false),
                    incomplete: available.is_none(),
                },
            ))
            .expect("write peer result");
        writer.flush().expect("flush peer result");
    });
    (claim, thread)
}

#[derive(Clone, Copy)]
enum ExactProbeReply {
    Correlated,
    ClaimDisappears,
    Close,
    DelayedAcceptance(Duration),
    Timeout,
    WrongAcceptance,
}

fn spawn_exact_probe_daemon(
    root: &TempDir,
    session_id: &str,
    reply: ExactProbeReply,
) -> (SessionClaim, JoinHandle<()>) {
    let id = session(session_id);
    let mut claim = claim_session(root.path(), &id).expect("claim exact session");
    claim.reclaim_stale_socket().expect("reclaim exact socket");
    let listener = UnixListener::bind(claim.socket_path()).expect("bind exact socket");
    claim.publish(false).expect("publish exact claim");
    let claim_path = claim.claim_path.clone();
    let wrong_project = root.path().join("wrong");
    let project = root.path().join("project");
    let thread = std::thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept exact probe");
        if matches!(reply, ExactProbeReply::Close) {
            return;
        }
        if matches!(reply, ExactProbeReply::Timeout) {
            std::thread::sleep(PROBE_TIMEOUT + Duration::from_millis(50));
            return;
        }
        let reader_stream = stream.try_clone().expect("clone exact stream");
        let mut reader = tau_proto::HarnessInputReader::new(BufReader::new(reader_stream));
        let mut writer = tau_proto::HarnessOutputWriter::new(BufWriter::new(stream));
        match reader.read_message().expect("read exact hello") {
            Some(tau_proto::HarnessInputMessage::Hello(hello))
                if hello.expected_session_id.as_ref() == Some(&id) => {}
            other => panic!("expected exact hello, got {other:?}"),
        }
        let tolerate_disconnect = if let ExactProbeReply::DelayedAcceptance(delay) = reply {
            std::thread::sleep(delay);
            true
        } else {
            false
        };
        let accepted_id = if matches!(reply, ExactProbeReply::WrongAcceptance) {
            session("wrong-exact-acceptance")
        } else {
            id.clone()
        };
        let acceptance = writer.write_message(&tau_proto::HarnessOutputMessage::SessionAccepted(
            tau_proto::SessionAccepted {
                session_id: accepted_id,
                harness_protocol_version: None,
            },
        ));
        if tolerate_disconnect && acceptance.is_err() {
            return;
        }
        acceptance.expect("write exact acceptance");
        let flush = writer.flush();
        if tolerate_disconnect && flush.is_err() {
            return;
        }
        flush.expect("flush exact acceptance");
        if matches!(reply, ExactProbeReply::WrongAcceptance) {
            return;
        }
        let request = match reader.read_message().expect("read exact request") {
            Some(tau_proto::HarnessInputMessage::GetCurrentSession(request)) => request,
            other => panic!("expected current-session request, got {other:?}"),
        };
        if matches!(reply, ExactProbeReply::ClaimDisappears) {
            std::fs::remove_file(&claim_path).expect("remove claim before probe reply");
        }
        writer
            .write_message(&tau_proto::HarnessOutputMessage::CurrentSessionResult(
                tau_proto::CurrentSessionResult {
                    request_id: "unrelated".to_owned(),
                    session_id: id.clone(),
                    project_root: wrong_project,
                },
            ))
            .expect("write unrelated result");
        writer
            .write_message(&tau_proto::HarnessOutputMessage::CurrentSessionResult(
                tau_proto::CurrentSessionResult {
                    request_id: request.request_id,
                    session_id: id,
                    project_root: project,
                },
            ))
            .expect("write correlated result");
        writer.flush().expect("flush exact results");
    });
    (claim, thread)
}

/// Session ids, rather than process ids or runtime generations, must produce
/// stable bounded claim and socket paths.
#[test]
fn session_keyed_paths_are_deterministic_and_short() {
    let root = bounded_runtime_root();
    let _override = override_runtime_dir(root.path());
    let id = session(&"s".repeat(tau_proto::SESSION_SCOPED_ID_MAX_LEN));
    let first = harness_path_for_session(&id);
    assert_eq!(first, harness_path_for_session(&id));
    assert_eq!(
        first
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::len),
        Some(4)
    );
    let expected_digest = blake3::hash(id.as_str().as_bytes()).to_hex().to_string();
    assert_eq!(
        first,
        root.path()
            .join("tau")
            .join("harnesses")
            .join("sockets")
            .join(&expected_digest[..4])
    );
}

/// A runtime parent containing the current PID must not make deterministic
/// session-keyed socket paths appear process-derived.
#[test]
fn session_keyed_paths_accept_pid_containing_runtime_parent() {
    let root = bounded_runtime_root();
    let pid = std::process::id().to_string();
    let runtime_parent = root.path().join(&pid);
    let _override = override_runtime_dir(&runtime_parent);
    let id = session("session-with-pid-parent");
    let first = harness_path_for_session(&id);
    assert!(
        first.to_string_lossy().contains(&pid),
        "regression fixture must contain the current PID"
    );
    let expected_digest = blake3::hash(id.as_str().as_bytes()).to_hex().to_string();
    assert_eq!(
        first,
        runtime_parent
            .join("tau")
            .join("harnesses")
            .join("sockets")
            .join(&expected_digest[..4])
    );
}

/// An absent claim and an unlocked stale claim both linearize as not running;
/// ordinary resolution must never create or delete runtime paths.
#[test]
fn absent_and_unlocked_claims_are_not_running() {
    let root = bounded_runtime_root();
    let _override = override_runtime_dir(root.path());
    let id = session("session-a");
    assert_eq!(
        find_harness_for_session(id.as_str()).expect("absent lookup"),
        None
    );
    let claim = claim_session(root.path(), &id).expect("claim session");
    let path = claim.claim_path.clone();
    drop(claim);
    std::fs::write(&path, b"stale").expect("stale residue");
    std::fs::set_permissions(&path, Permissions::from_mode(0o600)).expect("claim mode");
    assert_eq!(
        find_harness_for_session(id.as_str()).expect("unlocked lookup"),
        None
    );
    assert!(path.exists(), "resolver must not clean unlocked residue");
}

/// Exactly one concurrent daemon may own a session claim, and a losing starter
/// must not disturb the winner's deterministic socket path.
#[test]
fn concurrent_claim_loser_cannot_reclaim_winner() {
    let root = bounded_runtime_root();
    let _override = override_runtime_dir(root.path());
    let id = session("session-race");
    let winner = claim_session(root.path(), &id).expect("winner claim");
    let error = claim_session(root.path(), &id)
        .err()
        .expect("loser must fail");
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    assert_eq!(
        winner.socket_path(),
        socket_path(&harness_path_for_session(&id))
    );
}

/// A contended claim without a ready exact responder is incomplete rather than
/// absent, preventing a caller from routing around startup.
#[test]
fn contended_unreachable_claim_is_incomplete() {
    let root = bounded_runtime_root();
    let _override = override_runtime_dir(root.path());
    let id = session("session-starting");
    let mut claim = claim_session(root.path(), &id).expect("claim session");
    claim.publish(false).expect("publish diagnostics");
    assert!(matches!(
        find_harness_for_session(id.as_str()),
        Err(FindHarnessForSessionError::Incomplete { session_id }) if session_id == id.as_str()
    ));
}

/// Strict claim scanning tolerates the short locked-but-unpublished startup
/// interval, then validates the complete record without weakening ownership.
#[test]
fn contended_claim_scan_waits_for_initial_publication() {
    let _serial = TEST_DISCOVERY_SERIAL.lock().expect("discovery serial lock");
    let root = bounded_runtime_root();
    let _override = override_runtime_dir(root.path());
    let id = session("session-publishing");
    let mut claim = claim_session(root.path(), &id).expect("claim session");
    let barriers = Arc::new((Barrier::new(2), Barrier::new(2)));
    *TEST_CLAIM_READ_RETRY_BARRIERS
        .lock()
        .expect("claim retry barriers lock poisoned") = Some(Arc::clone(&barriers));
    let publisher = std::thread::spawn(move || {
        barriers.0.wait();
        claim.publish(false).expect("publish diagnostics");
        barriers.1.wait();
        claim
    });

    let records = list_running_claim_records().expect("scan publishing claim");
    let claim = publisher.join().expect("publisher thread");
    *TEST_CLAIM_READ_RETRY_BARRIERS
        .lock()
        .expect("claim retry barriers lock poisoned") = None;

    assert_eq!(records, vec![claim.record.clone()]);
}

/// A permanently malformed live claim still fails strict discovery after the
/// bounded publication grace instead of being omitted or accepted.
#[test]
fn contended_claim_scan_rejects_permanently_malformed_record() {
    let _serial = TEST_DISCOVERY_SERIAL.lock().expect("discovery serial lock");
    let root = bounded_runtime_root();
    let _override = override_runtime_dir(root.path());
    let id = session("session-malformed");
    let mut claim = claim_session(root.path(), &id).expect("claim session");
    claim
        .file
        .write_all(b"\xa1")
        .expect("write malformed record");
    claim.file.flush().expect("flush malformed record");

    assert_eq!(
        list_running_claim_records().expect_err("malformed claim must fail"),
        ClaimScanFailure::DecodeAfterPublicationGrace(ClaimReadFailure::CborIncomplete)
    );
}

/// Only the lock winner may reclaim a same-owner stale socket, while a
/// non-socket path at the deterministic address fails closed.
#[test]
fn claim_owner_reclaims_only_stale_socket() {
    let root = bounded_runtime_root();
    let _override = override_runtime_dir(root.path());
    let id = session("session-stale");
    let claim = claim_session(root.path(), &id).expect("claim session");
    let stale = UnixListener::bind(claim.socket_path()).expect("create stale socket");
    drop(stale);
    fs2::FileExt::unlock(&claim.file).expect("simulate crash");
    let claim = claim_session(root.path(), &id).expect("restart claimant");
    claim.reclaim_stale_socket().expect("reclaim stale socket");
    assert!(!claim.socket_path().exists());
    std::fs::write(claim.socket_path(), b"not a socket").expect("blocking file");
    let error = claim
        .reclaim_stale_socket()
        .expect_err("non-socket must fail");
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
}

/// Two live sessions with a shared prefix must resolve independently. A
/// crash before publication must not strand the longer socket when the
/// shorter reservation disappears first.
#[test]
fn colliding_sessions_resolve_and_recover_their_own_sockets() {
    let _serial = TEST_DISCOVERY_SERIAL.lock().expect("discovery serial lock");
    let root = bounded_runtime_root();
    let _override = override_runtime_dir(root.path());
    let mut seen = HashMap::new();
    let (a, b) = (0..=65536)
        .find_map(|n| {
            let id = session(&format!("collision-{n}"));
            seen.insert(harness_path_for_session(&id), id.clone())
                .map(|other| (other, id))
        })
        .expect("four-digit collision");
    let first = claim_session(root.path(), &a).expect("claim first");
    // The creator pauses before flock. A competing opener wins the lock,
    // binds at five digits, then crashes before publication.
    let claim_path = claim_path(&b);
    let creator = OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(&claim_path)
        .expect("create claim without locking");
    let (second, daemon) = spawn_exact_probe_daemon(&root, b.as_str(), ExactProbeReply::Correlated);
    let path = second.socket_path().to_owned();
    assert_eq!(path.file_stem().expect("socket stem").len(), 5);
    let resolved = find_harness_for_session(b.as_str())
        .expect("lookup")
        .expect("found second");
    assert_eq!(socket_path(&resolved), path);
    daemon.join().expect("exact daemon");

    drop(first);
    second.file.set_len(0).expect("clear record");
    fs2::FileExt::unlock(&second.file).expect("simulate crash");
    let restarted = lock_session(creator, claim_path, root.path(), &b).expect("resume creator");
    assert_eq!(restarted.socket_path(), path);
    restarted.reclaim_stale_socket().expect("reclaim socket");
    assert!(!path.exists());
    drop(restarted);
    drop(second);
    assert!(std::fs::symlink_metadata(path.with_extension("owner")).is_err());
}

/// Pathname replacement cannot trick claim retirement into deleting a file the
/// daemon never locked.
#[test]
fn claim_retirement_preserves_replacement_inode() {
    let root = bounded_runtime_root();
    let _override = override_runtime_dir(root.path());
    let id = session("session-replaced-claim");
    let claim = claim_session(root.path(), &id).expect("claim session");
    let path = claim.claim_path.clone();
    std::fs::remove_file(&path).expect("unlink locked claim pathname");
    std::fs::write(&path, b"replacement").expect("create replacement claim");
    std::fs::set_permissions(&path, Permissions::from_mode(0o600)).expect("replacement mode");

    drop(claim);

    assert_eq!(
        std::fs::read(path).expect("replacement survives"),
        b"replacement"
    );
}

/// A contended record whose identity does not match its deterministic key is
/// incomplete and never routes to the key owner's socket.
#[test]
fn mismatched_contended_record_fails_closed() {
    let root = bounded_runtime_root();
    let _override = override_runtime_dir(root.path());
    let requested = session("session-requested");
    let other = session("session-other");
    let mut claim = claim_session(root.path(), &requested).expect("claim session");
    claim.record.session_id = other;
    claim
        .publish(false)
        .expect("publish mismatched diagnostics");

    assert!(matches!(
        find_harness_for_session(requested.as_str()),
        Err(FindHarnessForSessionError::Incomplete { session_id })
            if session_id == requested.as_str()
    ));
}

/// Strict listing reports a content-free key-mismatch category instead of
/// collapsing an incomplete raw claim scan into a generic failure.
#[test]
fn mismatched_contended_record_reports_scan_category() {
    let _serial = TEST_DISCOVERY_SERIAL.lock().expect("discovery serial lock");
    let root = bounded_runtime_root();
    let _override = override_runtime_dir(root.path());
    let requested = session("session-requested");
    let other = session("session-other");
    let mut claim = claim_session(root.path(), &requested).expect("claim session");
    claim.record.session_id = other;
    claim
        .publish(false)
        .expect("publish mismatched diagnostics");

    let error =
        list_running_sessions_tolerant().expect_err("mismatched scan must remain incomplete");

    assert_eq!(
        error.to_string(),
        "could not list every running session claim: claim record does not match its deterministic filename"
    );
    assert!(!error.to_string().contains(requested.as_str()));
}

/// Orderly retirement removes exactly the lock pathname owned by the claim.
#[test]
fn orderly_retirement_removes_owned_claim() {
    let root = bounded_runtime_root();
    let _override = override_runtime_dir(root.path());
    let id = session("session-retired");
    let claim = claim_session(root.path(), &id).expect("claim session");
    let path = claim.claim_path.clone();

    claim.retire().expect("retire claim");

    assert!(!path.exists());
    assert_eq!(
        find_harness_for_session(id.as_str()).expect("retired lookup"),
        None
    );
}

/// Both local listing and peer discovery bound raw directory traversal, not
/// only the number of valid live records they happen to return.
#[test]
fn ignored_entry_flood_marks_local_and_peer_listing_incomplete() {
    let _serial = TEST_DISCOVERY_SERIAL.lock().expect("discovery serial lock");
    let root = bounded_runtime_root();
    let _override = override_runtime_dir(root.path());
    let id = session("entry-flood-bootstrap");
    drop(claim_session(root.path(), &id).expect("prepare claim directory"));
    let claims = claims_dir();
    for index in 0..=MAX_DIRECTORY_ENTRIES {
        std::fs::write(claims.join(format!("ignored-{index}")), b"").expect("ignored entry");
    }

    let error = list_running_sessions().expect_err("local listing must reject exhaustion");
    assert_eq!(
        error.to_string(),
        format!(
            "could not list every running session claim: claims directory exceeded the {MAX_DIRECTORY_ENTRIES}-entry scan limit"
        )
    );
    assert!(
        list_running_claim_records().is_err(),
        "peer listing must reject the same raw-entry exhaustion"
    );
}

/// Whole-call admission is non-queued and restores every slot after release.
#[test]
fn peer_discovery_whole_call_admission_is_non_queued() {
    let _serial = TEST_DISCOVERY_SERIAL.lock().expect("discovery serial lock");
    let permits = (0..MAX_DISCOVERY_CALLS)
        .map(|_| DiscoveryCallPermit::try_acquire().expect("discovery permit"))
        .collect::<Vec<_>>();
    assert!(DiscoveryCallPermit::try_acquire().is_none());
    drop(permits);
    assert!(DiscoveryCallPermit::try_acquire().is_some());
}

/// A blocked claim-directory scan returns at the one whole-call deadline while
/// its permit remains charged until the isolated worker exits.
#[test]
fn peer_discovery_slow_storage_isolated_by_total_deadline() {
    let _serial = TEST_DISCOVERY_SERIAL.lock().expect("discovery serial lock");
    let root = bounded_runtime_root();
    let _override = override_runtime_dir(root.path());
    let id = session("slow-scan-bootstrap");
    drop(claim_session(root.path(), &id).expect("prepare claim directory"));
    *TEST_DISCOVERY_SCAN_DELAY
        .lock()
        .expect("scan delay lock poisoned") = Some((claims_dir(), 2_100));
    let started = Instant::now();

    let snapshot = discover_peer_sessions(
        None,
        SESSION_DISCOVERY_MAX_RESULTS,
        "",
        DiscoveryCallPermit::try_acquire().expect("discovery permit"),
    );

    *TEST_DISCOVERY_SCAN_DELAY
        .lock()
        .expect("scan delay lock poisoned") = None;
    assert!(started.elapsed() < DISCOVERY_TIMEOUT + Duration::from_secs(1));
    assert!(snapshot.sessions.is_empty());
    assert!(snapshot.scan_truncated);
    let worker_deadline = Instant::now() + Duration::from_secs(1);
    while ACTIVE_DISCOVERY_WORKERS.load(Ordering::Acquire) != 0 {
        assert!(
            Instant::now() < worker_deadline,
            "isolated discovery worker did not retire"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Result-limit truncation remains explicit after exact admission and a
/// positive peer-entrypoint response.
#[test]
fn peer_discovery_reports_result_truncation() {
    let _serial = TEST_DISCOVERY_SERIAL.lock().expect("discovery serial lock");
    let root = bounded_runtime_root();
    let _override = override_runtime_dir(root.path());
    let (claim, daemon) = spawn_peer_daemon(&root, "peer-result-limit", Some(true));

    let snapshot = discover_peer_sessions(
        None,
        0,
        "",
        DiscoveryCallPermit::try_acquire().expect("discovery permit"),
    );

    assert!(snapshot.sessions.is_empty());
    assert!(snapshot.truncated);
    assert!(!snapshot.scan_truncated);
    daemon.join().expect("peer daemon");
    drop(claim);
}

/// An authentication I/O failure is not an authoritative policy denial.
#[test]
fn peer_discovery_keeps_other_peers_when_callback_incomplete() {
    let _serial = TEST_DISCOVERY_SERIAL.lock().expect("discovery serial lock");
    let root = bounded_runtime_root();
    let _override = override_runtime_dir(root.path());
    for decision in [Some(false), None] {
        let (_live, good) = spawn_peer_daemon(&root, "peer-good", Some(true));
        let (_other, other) = spawn_peer_daemon(&root, "peer-other", decision);
        let snapshot = discover_peer_sessions(
            None,
            SESSION_DISCOVERY_MAX_RESULTS,
            "caller",
            DiscoveryCallPermit::try_acquire().expect("permit"),
        );
        assert_eq!(snapshot.scan_truncated, decision.is_none());
        assert_eq!(snapshot.sessions.len(), 1);
        assert_eq!(snapshot.sessions[0].session_id, "peer-good");
        good.join().expect("good");
        other.join().expect("other");
    }
}

/// One failed opted-in probe marks the scan incomplete without suppressing an
/// independently exact-admitted compatible peer.
#[test]
fn peer_discovery_preserves_verified_results_after_probe_failure() {
    let _serial = TEST_DISCOVERY_SERIAL.lock().expect("discovery serial lock");
    let root = bounded_runtime_root();
    let _override = override_runtime_dir(root.path());
    let (live_claim, live_daemon) = spawn_peer_daemon(&root, "peer-live", Some(true));
    let blocked_id = session("peer-blocked");
    let mut blocked_claim =
        claim_session(root.path(), &blocked_id).expect("claim blocked peer session");
    blocked_claim
        .reclaim_stale_socket()
        .expect("reclaim blocked socket");
    let blocked_listener =
        UnixListener::bind(blocked_claim.socket_path()).expect("bind blocked peer socket");
    blocked_claim
        .publish(true)
        .expect("publish blocked peer claim");

    let snapshot = discover_peer_sessions(
        None,
        SESSION_DISCOVERY_MAX_RESULTS,
        "",
        DiscoveryCallPermit::try_acquire().expect("discovery permit"),
    );

    assert_eq!(
        snapshot
            .sessions
            .iter()
            .map(|session| session.session_id.as_str())
            .collect::<Vec<_>>(),
        vec!["peer-live"]
    );
    assert!(snapshot.scan_truncated);
    live_daemon.join().expect("live peer daemon");
    drop(live_claim);
    drop(blocked_listener);
    drop(blocked_claim);
}

/// A full worker wave of incompatible or nonreplying peers cannot spend the
/// whole-call budget before a later compatible peer receives a probe.
#[test]
fn peer_discovery_bounds_each_candidate_before_later_healthy_peer() {
    let _serial = TEST_DISCOVERY_SERIAL.lock().expect("discovery serial lock");
    let root = bounded_runtime_root();
    let _override = override_runtime_dir(root.path());
    let mut blocked = Vec::new();
    for index in 0..MAX_DISCOVERY_PROBES {
        let id = session(&format!("a-blocked-{index}"));
        let mut claim = claim_session(root.path(), &id).expect("claim blocked peer");
        claim
            .reclaim_stale_socket()
            .expect("reclaim blocked peer socket");
        let listener = UnixListener::bind(claim.socket_path()).expect("bind blocked peer socket");
        claim.publish(true).expect("publish blocked peer claim");
        blocked.push((claim, listener));
    }
    let (live_claim, live_daemon) = spawn_peer_daemon(&root, "z-peer-live", Some(true));

    let snapshot = discover_peer_sessions(
        None,
        SESSION_DISCOVERY_MAX_RESULTS,
        "",
        DiscoveryCallPermit::try_acquire().expect("discovery permit"),
    );

    assert_eq!(
        snapshot
            .sessions
            .iter()
            .map(|session| session.session_id.as_str())
            .collect::<Vec<_>>(),
        vec!["z-peer-live"]
    );
    assert!(snapshot.scan_truncated);
    live_daemon.join().expect("live peer daemon");
    drop(live_claim);
    drop(blocked);
}

/// Peer scheduling protects the caller's own healthy session from deadline
/// pressure, then keeps every other candidate deterministic by session id.
#[test]
fn peer_discovery_prioritizes_current_session_before_sorted_peers() {
    let record = |session_id: &str| ClaimRecord {
        version: CLAIM_VERSION,
        socket_prefix_len: MIN_PREFIX,
        session_id: session(session_id),
        project_root: PathBuf::from("/project"),
        peer_entrypoint: true,
    };
    let mut records = vec![record("a-peer"), record("z-current"), record("b-peer")];

    prioritize_peer_claims(&mut records, "z-current");

    assert_eq!(
        records
            .iter()
            .map(|record| record.session_id.as_str())
            .collect::<Vec<_>>(),
        vec!["z-current", "a-peer", "b-peer"]
    );
}

/// Saturated global probe slots keep the candidate queued through the total
/// deadline; cancellation prevents a socket connect after return.
#[test]
fn peer_discovery_total_deadline_cancels_queued_probe_before_io() {
    let _serial = TEST_DISCOVERY_SERIAL.lock().expect("discovery serial lock");
    let root = bounded_runtime_root();
    let _override = override_runtime_dir(root.path());
    let id = session("peer-queued");
    let mut claim = claim_session(root.path(), &id).expect("claim queued peer");
    claim.reclaim_stale_socket().expect("reclaim queued socket");
    let listener = UnixListener::bind(claim.socket_path()).expect("bind queued socket");
    listener
        .set_nonblocking(true)
        .expect("set queued listener nonblocking");
    claim.publish(true).expect("publish queued peer");
    let cancelled = AtomicBool::new(false);
    let slots = (0..MAX_DISCOVERY_PROBES)
        .map(|_| {
            DiscoveryProbeSlot::acquire(Instant::now() + Duration::from_secs(3), &cancelled)
                .expect("probe slot")
        })
        .collect::<Vec<_>>();

    let snapshot = discover_peer_sessions(
        None,
        SESSION_DISCOVERY_MAX_RESULTS,
        "",
        DiscoveryCallPermit::try_acquire().expect("discovery permit"),
    );

    assert!(snapshot.sessions.is_empty());
    assert!(snapshot.scan_truncated);
    assert!(matches!(
        listener.accept(),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock
    ));
    assert_eq!(ACTIVE_DISCOVERY_WORKERS.load(Ordering::Acquire), 0);
    drop(slots);
}

/// Exact resolution rechecks cancellation after reading the authoritative
/// claim and before performing any socket I/O.
#[test]
fn find_harness_for_session_checks_cancellation_after_claim_read() {
    let _serial = TEST_DISCOVERY_SERIAL.lock().expect("discovery serial lock");
    let root = bounded_runtime_root();
    let _override = override_runtime_dir(root.path());
    let id = session("cancel-after-claim");
    let mut claim = claim_session(root.path(), &id).expect("claim session");
    claim.reclaim_stale_socket().expect("reclaim socket");
    let listener = UnixListener::bind(claim.socket_path()).expect("bind socket");
    listener
        .set_nonblocking(true)
        .expect("set listener nonblocking");
    claim.publish(false).expect("publish claim");
    TEST_CANCEL_AFTER_CLAIM_READ.store(true, Ordering::Release);
    let cancelled = AtomicBool::new(false);

    assert!(matches!(
        find_harness_for_session_until(
            id.as_str(),
            Instant::now() + Duration::from_secs(1),
            &cancelled,
        ),
        Err(FindHarnessForSessionError::Incomplete { .. })
    ));
    assert!(cancelled.load(Ordering::Acquire));
    assert!(matches!(
        listener.accept(),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock
    ));
}

/// Exact discovery ignores unrelated current-session responses and accepts only
/// the correlated response for the admitted immutable session.
#[test]
fn exact_session_probe_correlates_authoritative_response() {
    let _serial = TEST_DISCOVERY_SERIAL.lock().expect("discovery serial lock");
    let root = bounded_runtime_root();
    let _override = override_runtime_dir(root.path());
    let id = session("exact-correlated");
    let (claim, daemon) = spawn_exact_probe_daemon(&root, id.as_str(), ExactProbeReply::Correlated);
    let expected_project = root.path().join("project");

    assert_eq!(
        probe_exact_session(
            &harness_path_for_session(&id),
            &id,
            Instant::now() + Duration::from_secs(1),
            &AtomicBool::new(false),
            ExactProbeTiming::FastStages,
        ),
        Some(RunningSession {
            session_id: id,
            project_root: expected_project,
        })
    );
    daemon.join().expect("exact daemon");
    drop(claim);
}

/// Timeout and closure before a complete correlated response both classify the
/// exact claimed daemon as unresponsive.
#[test]
fn exact_session_probe_maps_timeout_and_closure_to_unresponsive() {
    let _serial = TEST_DISCOVERY_SERIAL.lock().expect("discovery serial lock");
    for (suffix, reply) in [
        ("close", ExactProbeReply::Close),
        ("timeout", ExactProbeReply::Timeout),
    ] {
        let root = bounded_runtime_root();
        let _override = override_runtime_dir(root.path());
        let id = session(&format!("exact-{suffix}"));
        let (claim, daemon) = spawn_exact_probe_daemon(&root, id.as_str(), reply);

        assert_eq!(
            probe_exact_session(
                &harness_path_for_session(&id),
                &id,
                Instant::now() + Duration::from_secs(1),
                &AtomicBool::new(false),
                ExactProbeTiming::FastStages,
            ),
            None
        );
        daemon.join().expect("exact daemon");
        drop(claim);
    }
}

/// Targeted delivery gives an already-connected exact responder enough time to
/// finish a loaded handshake that exceeds the ordinary fast probe stage.
#[test]
fn message_delivery_lookup_allows_slow_post_connect_handshake() {
    let _serial = TEST_DISCOVERY_SERIAL.lock().expect("discovery serial lock");
    let root = bounded_runtime_root();
    let _override = override_runtime_dir(root.path());
    let id = session("delivery-slow-handshake");
    let delay = PROBE_TIMEOUT + Duration::from_millis(100);
    let (claim, daemon) = spawn_exact_probe_daemon(
        &root,
        id.as_str(),
        ExactProbeReply::DelayedAcceptance(delay),
    );

    assert_eq!(
        find_harness_for_message_delivery_until(
            id.as_str(),
            Instant::now() + Duration::from_secs(2),
            &AtomicBool::new(false),
        ),
        Ok(Some(harness_path_for_session(&id)))
    );

    daemon.join().expect("exact daemon");
    drop(claim);
}

/// Ordinary exact lookup retains its fast stage budget instead of inheriting
/// the targeted message-delivery handshake allowance.
#[test]
fn ordinary_lookup_rejects_slow_post_connect_handshake() {
    let _serial = TEST_DISCOVERY_SERIAL.lock().expect("discovery serial lock");
    let root = bounded_runtime_root();
    let _override = override_runtime_dir(root.path());
    let id = session("ordinary-slow-handshake");
    let delay = PROBE_TIMEOUT + Duration::from_millis(100);
    let (claim, daemon) = spawn_exact_probe_daemon(
        &root,
        id.as_str(),
        ExactProbeReply::DelayedAcceptance(delay),
    );

    assert!(matches!(
        find_harness_for_session_until(
            id.as_str(),
            Instant::now() + Duration::from_secs(2),
            &AtomicBool::new(false),
        ),
        Err(FindHarnessForSessionError::Incomplete { .. })
    ));

    daemon.join().expect("exact daemon");
    drop(claim);
}

/// The delivery-specific allowance starts after connection, has one absolute
/// ten-second budget, and never extends a shorter overall operation deadline.
#[test]
fn message_delivery_handshake_deadline_is_bounded_once() {
    let connected_at = Instant::now();
    let long_overall = connected_at + Duration::from_secs(30);
    let short_overall = connected_at + Duration::from_secs(3);

    assert_eq!(
        ExactProbeTiming::MessageDelivery.post_connect_deadline(long_overall, connected_at),
        connected_at + MESSAGE_DELIVERY_HANDSHAKE_TIMEOUT
    );
    assert_eq!(
        ExactProbeTiming::MessageDelivery.post_connect_deadline(short_overall, connected_at),
        short_overall
    );
    assert_eq!(
        ExactProbeTiming::MessageDelivery.remaining(
            connected_at + MESSAGE_DELIVERY_HANDSHAKE_TIMEOUT,
            &AtomicBool::new(false),
            connected_at + Duration::from_secs(9),
        ),
        Some(Duration::from_secs(1))
    );
}

/// A silent connected recipient remains bounded by the shorter overall
/// delivery deadline rather than receiving an unbounded handshake wait.
#[test]
fn message_delivery_lookup_observes_shorter_overall_deadline() {
    let _serial = TEST_DISCOVERY_SERIAL.lock().expect("discovery serial lock");
    let root = bounded_runtime_root();
    let _override = override_runtime_dir(root.path());
    let id = session("delivery-short-overall");
    let (claim, daemon) = spawn_exact_probe_daemon(&root, id.as_str(), ExactProbeReply::Timeout);
    let started = Instant::now();

    assert!(matches!(
        find_harness_for_message_delivery_until(
            id.as_str(),
            started + Duration::from_millis(100),
            &AtomicBool::new(false),
        ),
        Err(FindHarnessForSessionError::Incomplete { .. })
    ));
    assert!(started.elapsed() < Duration::from_secs(1));

    daemon.join().expect("exact daemon");
    drop(claim);
}

/// Cancellation interrupts a silent delivery handshake promptly so its
/// isolated lookup worker can release process-wide admission capacity.
#[test]
fn message_delivery_lookup_cancellation_interrupts_silent_handshake() {
    let _serial = TEST_DISCOVERY_SERIAL.lock().expect("discovery serial lock");
    let root = bounded_runtime_root();
    let _override = override_runtime_dir(root.path());
    let id = session("delivery-cancel-silent");
    let mut claim = claim_session(root.path(), &id).expect("claim exact session");
    claim.reclaim_stale_socket().expect("reclaim exact socket");
    let listener = UnixListener::bind(claim.socket_path()).expect("bind exact socket");
    claim.publish(false).expect("publish exact claim");
    let (hello_tx, hello_rx) = mpsc::sync_channel(1);
    let daemon_id = id.clone();
    let daemon = std::thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept exact probe");
        let mut reader = tau_proto::HarnessInputReader::new(BufReader::new(stream));
        match reader.read_message().expect("read exact hello") {
            Some(tau_proto::HarnessInputMessage::Hello(hello))
                if hello.expected_session_id.as_ref() == Some(&daemon_id) => {}
            other => panic!("expected exact hello, got {other:?}"),
        }
        hello_tx.send(()).expect("report exact hello");
        std::thread::sleep(Duration::from_secs(1));
    });
    let cancelled = Arc::new(AtomicBool::new(false));
    let worker_cancelled = Arc::clone(&cancelled);
    let worker_id = id.clone();
    let worker_runtime_dir = root.path().to_path_buf();
    let worker = std::thread::spawn(move || {
        with_runtime_dir(Some(&worker_runtime_dir), || {
            find_harness_for_message_delivery_until(
                worker_id.as_str(),
                Instant::now() + Duration::from_secs(10),
                &worker_cancelled,
            )
        })
    });
    hello_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("delivery hello");
    let cancelled_at = Instant::now();

    cancelled.store(true, Ordering::Release);

    assert!(matches!(
        worker.join().expect("delivery lookup worker"),
        Err(FindHarnessForSessionError::Incomplete { .. })
    ));
    assert!(
        cancelled_at.elapsed() < Duration::from_millis(500),
        "cancelled delivery lookup retained its worker too long"
    );
    daemon.join().expect("exact daemon");
    drop(claim);
}

/// The longer targeted handshake allowance still rejects a responder whose
/// admission identity differs from the claimed recipient session.
#[test]
fn message_delivery_lookup_rejects_mismatched_acceptance() {
    let _serial = TEST_DISCOVERY_SERIAL.lock().expect("discovery serial lock");
    let root = bounded_runtime_root();
    let _override = override_runtime_dir(root.path());
    let id = session("delivery-wrong-acceptance");
    let (claim, daemon) =
        spawn_exact_probe_daemon(&root, id.as_str(), ExactProbeReply::WrongAcceptance);

    assert!(matches!(
        find_harness_for_message_delivery_until(
            id.as_str(),
            Instant::now() + Duration::from_secs(2),
            &AtomicBool::new(false),
        ),
        Err(FindHarnessForSessionError::Incomplete { .. })
    ));

    daemon.join().expect("exact daemon");
    drop(claim);
}

/// Every blocking probe stage derives its remaining allowance from one absolute
/// deadline rather than restarting the per-probe cap.
#[test]
fn probe_stage_budget_observes_one_absolute_deadline() {
    let cancelled = AtomicBool::new(false);
    let started = Instant::now();
    let deadline = started + PROBE_TIMEOUT;

    assert_eq!(
        probe_remaining_at(deadline, &cancelled, started),
        Some(PROBE_TIMEOUT)
    );
    assert_eq!(
        probe_remaining_at(
            deadline,
            &cancelled,
            started + PROBE_TIMEOUT - Duration::from_millis(10),
        ),
        Some(Duration::from_millis(10))
    );
    assert_eq!(
        probe_remaining_at(deadline, &cancelled, deadline),
        Some(Duration::ZERO)
    );
    assert_eq!(
        probe_remaining_at(deadline, &cancelled, deadline + Duration::from_nanos(1)),
        None
    );
    cancelled.store(true, Ordering::Release);
    assert_eq!(probe_remaining_at(deadline, &cancelled, started), None);
}

/// Public running-session listing isolates blocking claim traversal behind the
/// same whole-call deadline as peer discovery.
#[test]
fn running_session_list_isolates_slow_storage() {
    let _serial = TEST_DISCOVERY_SERIAL.lock().expect("discovery serial lock");
    let root = bounded_runtime_root();
    let _override = override_runtime_dir(root.path());
    let id = session("slow-list-bootstrap");
    drop(claim_session(root.path(), &id).expect("prepare claim directory"));
    *TEST_DISCOVERY_SCAN_DELAY
        .lock()
        .expect("scan delay lock poisoned") = Some((claims_dir(), 2_100));
    let started = Instant::now();

    let result = list_running_sessions();

    *TEST_DISCOVERY_SCAN_DELAY
        .lock()
        .expect("scan delay lock poisoned") = None;
    assert_eq!(
        result.expect_err("slow scan must expire").to_string(),
        "could not list every running session claim: claim scan deadline expired"
    );
    assert!(started.elapsed() < DISCOVERY_TIMEOUT + Duration::from_secs(1));
    let worker_deadline = Instant::now() + Duration::from_secs(1);
    while ACTIVE_DISCOVERY_WORKERS.load(Ordering::Acquire) != 0 {
        assert!(
            Instant::now() < worker_deadline,
            "isolated listing worker did not retire"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Every raw-scan failure category renders bounded operational context without
/// claim paths, session identities, or record bodies.
#[test]
fn claim_scan_failures_render_safe_actionable_categories() {
    let cases = [
        (
            ClaimScanFailure::DeadlineExpired,
            "claim scan deadline expired",
        ),
        (
            ClaimScanFailure::ReadDirectory(io::ErrorKind::PermissionDenied),
            "could not read claims directory (permission denied)",
        ),
        (
            ClaimScanFailure::ReadEntry(io::ErrorKind::InvalidData),
            "could not enumerate a claims directory entry (invalid data)",
        ),
        (
            ClaimScanFailure::EntryLimitExceeded,
            "claims directory exceeded the 4096-entry scan limit",
        ),
        (
            ClaimScanFailure::OpenClaim(io::ErrorKind::TooManyLinks),
            "could not open a claim file (too many links)",
        ),
        (
            ClaimScanFailure::ValidateClaim(io::ErrorKind::PermissionDenied),
            "claim file metadata validation failed (permission denied)",
        ),
        (
            ClaimScanFailure::LockClaim(io::ErrorKind::Unsupported),
            "could not test a claim file lock (unsupported)",
        ),
        (
            ClaimScanFailure::ReadClaim(ClaimReadFailure::Read(io::ErrorKind::Other)),
            "claim record validation failed (read I/O: other error)",
        ),
        (
            ClaimScanFailure::ReadClaim(ClaimReadFailure::Metadata(
                io::ErrorKind::PermissionDenied,
            )),
            "claim record validation failed (metadata I/O: permission denied)",
        ),
        (
            ClaimScanFailure::ReadClaim(ClaimReadFailure::Seek(io::ErrorKind::Unsupported)),
            "claim record validation failed (seek I/O: unsupported)",
        ),
        (
            ClaimScanFailure::ClaimKeyMismatch,
            "claim record does not match its deterministic filename",
        ),
        (
            ClaimScanFailure::DuplicateSessionId,
            "duplicate session identity in contended claim records",
        ),
        (
            ClaimScanFailure::WorkerStopped,
            "claim scan worker stopped before reporting a result",
        ),
    ];

    for (failure, expected) in cases {
        assert_eq!(failure.to_string(), expected);
    }
}

/// Public listing returns only reachable claims and sorts their exact session
/// identities; an empty claim directory remains a successful empty result.
#[test]
fn running_session_list_is_reachable_sorted_and_empty_when_absent() {
    let _serial = TEST_DISCOVERY_SERIAL.lock().expect("discovery serial lock");
    let empty = bounded_runtime_root();
    {
        let _override = override_runtime_dir(empty.path());
        assert!(list_running_sessions().expect("empty listing").is_empty());
    }

    let root = bounded_runtime_root();
    let _override = override_runtime_dir(root.path());
    let (claim_b, daemon_b) =
        spawn_exact_probe_daemon(&root, "session-b", ExactProbeReply::Correlated);
    let (claim_a, daemon_a) =
        spawn_exact_probe_daemon(&root, "session-a", ExactProbeReply::Correlated);

    let sessions = list_running_sessions().expect("reachable listing");

    assert_eq!(
        sessions
            .iter()
            .map(|session| session.session_id.as_str())
            .collect::<Vec<_>>(),
        vec!["session-a", "session-b"]
    );
    daemon_a.join().expect("session-a daemon");
    daemon_b.join().expect("session-b daemon");
    drop((claim_a, claim_b));
}

/// Explicit diagnostic listing preserves exact-admitted compatible responders
/// while counting contended claims that cannot complete compatible admission.
#[test]
fn tolerant_running_session_list_counts_incomplete_claims() {
    let _serial = TEST_DISCOVERY_SERIAL.lock().expect("discovery serial lock");
    let root = bounded_runtime_root();
    let _override = override_runtime_dir(root.path());
    let blocked_id = session("a-session-blocked");
    let mut blocked_claim = claim_session(root.path(), &blocked_id).expect("claim blocked session");
    blocked_claim
        .reclaim_stale_socket()
        .expect("reclaim blocked socket");
    let blocked_listener =
        UnixListener::bind(blocked_claim.socket_path()).expect("bind blocked socket");
    blocked_claim
        .publish(false)
        .expect("publish blocked session claim");
    let (live_claim, live_daemon) =
        spawn_exact_probe_daemon(&root, "z-session-live", ExactProbeReply::Correlated);

    let snapshot = list_running_sessions_tolerant().expect("tolerant listing");

    assert_eq!(snapshot.incomplete_claims, 1);
    assert_eq!(
        snapshot
            .sessions
            .iter()
            .map(|session| session.session_id.as_str())
            .collect::<Vec<_>>(),
        vec!["z-session-live"]
    );
    live_daemon.join().expect("live session daemon");
    drop(live_claim);
    drop(blocked_listener);
    drop(blocked_claim);
}

/// Peer discovery ignores claims that did not opt in and exposes only the
/// project basename for an admitted peer.
#[test]
fn peer_discovery_requires_opt_in_and_redacts_project_path() {
    let _serial = TEST_DISCOVERY_SERIAL.lock().expect("discovery serial lock");
    let root = bounded_runtime_root();
    let _override = override_runtime_dir(root.path());
    let (live_claim, live_daemon) = spawn_peer_daemon(&root, "peer-redacted", Some(true));
    let quiet_id = session("peer-not-opted-in");
    let mut quiet_claim = claim_session(root.path(), &quiet_id).expect("claim quiet session");
    quiet_claim
        .reclaim_stale_socket()
        .expect("reclaim quiet socket");
    let quiet_listener = UnixListener::bind(quiet_claim.socket_path()).expect("bind quiet socket");
    quiet_listener
        .set_nonblocking(true)
        .expect("quiet nonblocking");
    quiet_claim.publish(false).expect("publish quiet claim");

    let snapshot = discover_peer_sessions(
        None,
        SESSION_DISCOVERY_MAX_RESULTS,
        "",
        DiscoveryCallPermit::try_acquire().expect("discovery permit"),
    );

    assert_eq!(snapshot.sessions.len(), 1);
    assert_eq!(snapshot.sessions[0].session_id, "peer-redacted");
    assert_eq!(
        snapshot.sessions[0].project_label.as_deref(),
        root.path().file_name().and_then(|name| name.to_str())
    );
    assert!(!format!("{:?}", snapshot.sessions).contains(&root.path().display().to_string()));
    assert!(matches!(
        quiet_listener.accept(),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock
    ));
    live_daemon.join().expect("live daemon");
    drop((live_claim, quiet_claim));
}

/// Ensures discovery applies the caller's explicit empty allowlist before
/// probing a remote target.
#[test]
fn peer_discovery_filters_denied_project_roots_before_probe() {
    let _serial = TEST_DISCOVERY_SERIAL.lock().expect("discovery serial lock");
    let root = bounded_runtime_root();
    let _override = override_runtime_dir(root.path());
    let denied_id = session("peer-policy-denied");
    let mut denied_claim =
        claim_session(Path::new("/srv/denied"), &denied_id).expect("claim denied peer");
    denied_claim
        .reclaim_stale_socket()
        .expect("reclaim denied peer socket");
    let denied_listener =
        UnixListener::bind(denied_claim.socket_path()).expect("bind denied peer socket");
    denied_listener
        .set_nonblocking(true)
        .expect("denied listener nonblocking");
    denied_claim.publish(true).expect("publish denied peer");
    let policy = tau_config::inter_session_policy::InterSessionPolicy {
        permissions: Default::default(),
        review_direct_messages: true,
        outgoing_notice: None,
        incoming_notice: None,
        allow_project_roots: Some(Vec::new()),
        deny_project_roots: None,
    };

    let snapshot = discover_peer_sessions_with_policy(
        None,
        SESSION_DISCOVERY_MAX_RESULTS,
        "peer-policy-current",
        DiscoveryCallPermit::try_acquire().expect("discovery permit"),
        &Access::fixture(policy),
    );

    assert!(snapshot.sessions.is_empty());
    assert!(!snapshot.truncated);
    assert!(!snapshot.scan_truncated);
    assert!(matches!(
        denied_listener.accept(),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock
    ));
    drop(denied_claim);
}

/// Ensures slow target snapshot capture remains inside the per-candidate and
/// whole-call discovery deadlines rather than serially delaying the caller.
#[test]
fn peer_discovery_bounds_slow_target_capture() {
    let _serial = TEST_DISCOVERY_SERIAL.lock().expect("discovery serial lock");
    let root = bounded_runtime_root();
    let _override = override_runtime_dir(root.path());
    assert_eq!(ACTIVE_TARGET_CAPTURE_JOBS.load(Ordering::Acquire), 0);
    let id = session("peer-slow-policy-capture");
    let mut claim = claim_session(root.path(), &id).expect("claim slow-capture peer");
    claim
        .reclaim_stale_socket()
        .expect("reclaim slow-capture socket");
    let listener = UnixListener::bind(claim.socket_path()).expect("bind slow-capture socket");
    listener
        .set_nonblocking(true)
        .expect("slow-capture listener nonblocking");
    claim.publish(true).expect("publish slow-capture claim");
    TEST_TARGET_CAPTURE_DELAY_MS.store(1_000, Ordering::Release);
    let started = Instant::now();

    let snapshot = discover_peer_sessions_with_policy(
        None,
        SESSION_DISCOVERY_MAX_RESULTS,
        "",
        DiscoveryCallPermit::try_acquire().expect("discovery permit"),
        &test_access(),
    );
    let returned_after = started.elapsed();

    TEST_TARGET_CAPTURE_DELAY_MS.store(0, Ordering::Release);
    wait_for_target_capture_jobs_to_drain(Duration::from_secs(2));
    assert_eq!(ACTIVE_TARGET_CAPTURE_JOBS.load(Ordering::Acquire), 0);
    assert!(returned_after < Duration::from_secs(1));
    assert!(snapshot.sessions.is_empty());
    assert!(snapshot.scan_truncated);
    assert!(matches!(
        listener.accept(),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock
    ));
    drop(claim);
}

/// Ensures timed-out detached target captures retain process-wide admission
/// until their filesystem work actually exits, then restore full capacity.
#[test]
fn timed_out_target_captures_remain_charged_until_worker_exit() {
    let _serial = TEST_DISCOVERY_SERIAL.lock().expect("discovery serial lock");
    let root = bounded_runtime_root();
    let _override = override_runtime_dir(root.path());
    assert_eq!(ACTIVE_TARGET_CAPTURE_JOBS.load(Ordering::Acquire), 0);
    let id = session("target-capture-admission");
    let mut claim = claim_session(root.path(), &id).expect("claim capture target");
    claim
        .reclaim_stale_socket()
        .expect("reclaim capture target socket");
    let _listener = UnixListener::bind(claim.socket_path()).expect("bind capture target socket");
    claim.publish(true).expect("publish capture target");
    let claim_path = claim_path(&id);
    let harness_path = harness_path_for_session(&id);
    let barrier = Arc::new(Barrier::new(MAX_TARGET_CAPTURE_JOBS + 1));
    TEST_TARGET_CAPTURE_DELAY_STARTED.store(0, Ordering::Release);
    TEST_TARGET_CAPTURE_DELAY_MS.store(2_000, Ordering::Release);
    let callers = (0..MAX_TARGET_CAPTURE_JOBS)
        .map(|_| {
            let barrier = Arc::clone(&barrier);
            let id = id.clone();
            let claim_path = claim_path.clone();
            let harness_path = harness_path.clone();
            std::thread::spawn(move || {
                barrier.wait();
                stable_claim_and_socket(
                    &claim_path,
                    &id,
                    &harness_path,
                    Instant::now() + Duration::from_millis(500),
                    &AtomicBool::new(false),
                )
            })
        })
        .collect::<Vec<_>>();
    barrier.wait();
    let started_deadline = Instant::now() + Duration::from_secs(1);
    while TEST_TARGET_CAPTURE_DELAY_STARTED.load(Ordering::Acquire) < MAX_TARGET_CAPTURE_JOBS
        && Instant::now() < started_deadline
    {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        TEST_TARGET_CAPTURE_DELAY_STARTED.load(Ordering::Acquire),
        MAX_TARGET_CAPTURE_JOBS
    );
    for caller in callers {
        assert!(caller.join().expect("capture caller").is_err());
    }
    assert_eq!(
        ACTIVE_TARGET_CAPTURE_JOBS.load(Ordering::Acquire),
        MAX_TARGET_CAPTURE_JOBS
    );
    assert!(TargetCapturePermit::try_acquire().is_none());
    TEST_TARGET_CAPTURE_DELAY_MS.store(0, Ordering::Release);
    wait_for_target_capture_jobs_to_drain(Duration::from_secs(3));
    assert_eq!(ACTIVE_TARGET_CAPTURE_JOBS.load(Ordering::Acquire), 0);
    assert!(TargetCapturePermit::try_acquire().is_some());
    TEST_TARGET_CAPTURE_DELAY_STARTED.store(0, Ordering::Release);
    drop(claim);
}

#[test]
fn lookup_capacity_wait_recovers_once_a_slot_is_released() {
    let mut slots = 0;
    let mut attempts = 0;
    let permit = wait_for_lookup_capacity(
        Instant::now() + Duration::from_secs(5),
        &AtomicBool::new(false),
        || {
            attempts += 1;
            let permit = usize::checked_sub(slots, 1).map(|remaining| slots = remaining);
            // Simulate another worker releasing a slot after a failed
            // acquisition.
            if attempts == 1 {
                slots += 1;
            }
            permit
        },
    );
    assert_eq!(permit, Some(()));
    assert_eq!(attempts, 2);
    assert_eq!(slots, 0);
}

#[test]
fn lookup_capacity_wait_stops_on_cancellation_deadline_or_exhaustion() {
    let mut attempts = 0;
    let deadline = Instant::now() + Duration::from_secs(5);
    assert_eq!(
        wait_for_lookup_capacity(deadline, &AtomicBool::new(false), || {
            attempts += 1;
            None::<()>
        }),
        None
    );
    assert_eq!(attempts, 4);

    let cancelled = AtomicBool::new(false);
    assert_eq!(
        wait_for_lookup_capacity(deadline, &cancelled, || {
            assert!(!cancelled.swap(true, Ordering::AcqRel));
            None::<()>
        }),
        None
    );
    assert_eq!(
        wait_for_lookup_capacity(Instant::now(), &AtomicBool::new(false), || Some(())),
        None
    );
}

/// Ensures an exact known session id cannot bypass the outbound project-root
/// denylist and the hidden target resolves like an absent daemon.
#[test]
fn exact_message_lookup_cannot_bypass_project_root_policy() {
    let _serial = TEST_DISCOVERY_SERIAL.lock().expect("discovery serial lock");
    let root = bounded_runtime_root();
    let _override = override_runtime_dir(root.path());
    let denied_id = session("message-policy-denied");
    let mut denied_claim =
        claim_session(Path::new("/srv/denied"), &denied_id).expect("claim denied target");
    denied_claim
        .reclaim_stale_socket()
        .expect("reclaim denied target socket");
    let denied_listener =
        UnixListener::bind(denied_claim.socket_path()).expect("bind denied target socket");
    denied_listener
        .set_nonblocking(true)
        .expect("denied target nonblocking");
    denied_claim.publish(true).expect("publish denied target");
    let policy = tau_config::inter_session_policy::InterSessionPolicy {
        permissions: Default::default(),
        review_direct_messages: true,
        outgoing_notice: None,
        incoming_notice: None,
        allow_project_roots: None,
        deny_project_roots: Some(vec![
            tau_config::inter_session_policy::ProjectRootGlob::new("/srv/denied".to_owned())
                .expect("project-root deny glob"),
        ]),
    };

    assert_eq!(
        find_permitted_message_target_until(
            denied_id.as_str(),
            Instant::now() + Duration::from_secs(1),
            &AtomicBool::new(false),
            &Access::fixture(policy),
        ),
        Ok(MessageTargetLookup::Unavailable)
    );
    assert!(matches!(
        denied_listener.accept(),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock
    ));
    drop(denied_claim);
}

/// A session that answers the probe but loses its claim before capture is
/// unavailable, even when no outbound policy could hide it.
#[test]
fn exact_message_lookup_handles_claim_disappearing_after_probe() {
    let _serial = TEST_DISCOVERY_SERIAL.lock().expect("discovery serial lock");
    let root = bounded_runtime_root();
    let _override = override_runtime_dir(root.path());
    let id = "message-claim-disappears";
    let (_claim, server) = spawn_exact_probe_daemon(&root, id, ExactProbeReply::ClaimDisappears);

    assert_eq!(
        find_permitted_message_target_until(
            id,
            Instant::now() + Duration::from_secs(2),
            &AtomicBool::new(false),
            &test_access(),
        ),
        Ok(MessageTargetLookup::Unavailable)
    );
    server.join().expect("exact probe responder");
}

/// An admitted target is valid only while both its project claim and its
/// socket identity still match the lookup snapshot.
#[test]
fn message_target_revalidates_project_root_and_same_session_restart() {
    let _serial = TEST_DISCOVERY_SERIAL.lock().expect("discovery serial lock");
    let root = bounded_runtime_root();
    let _override = override_runtime_dir(root.path());
    let id = "message-target-restarted";
    let denied_root = "/srv/denied";
    let policy = Access::fixture(tau_config::inter_session_policy::InterSessionPolicy {
        allow_project_roots: Some(vec![
            tau_config::inter_session_policy::ProjectRootGlob::new("/**".to_owned())
                .expect("allow all fixture projects"),
        ]),
        deny_project_roots: Some(vec![
            tau_config::inter_session_policy::ProjectRootGlob::new(denied_root.to_owned())
                .expect("project-root deny glob"),
        ]),
        ..Default::default()
    });
    let cancelled = AtomicBool::new(false);
    let deadline = || Instant::now() + Duration::from_secs(2);
    let lookup = || {
        let MessageTargetLookup::Found(target) =
            find_permitted_message_target_until(id, deadline(), &cancelled, &policy)
                .expect("complete exact lookup")
        else {
            panic!("expected an admitted message target");
        };
        target
    };
    let revalidate =
        |target| message_target_still_permitted(target, &policy, deadline(), &cancelled);
    let (mut claim, server) = spawn_exact_probe_daemon(&root, id, ExactProbeReply::Correlated);
    let target = lookup();
    server.join().expect("exact probe responder");
    assert!(
        revalidate(&target),
        "unchanged target should remain permitted"
    );

    // Change only the published root, leaving the socket pathname and inode
    // untouched. Restore it before isolating the restart case.
    claim.record.project_root = PathBuf::from(denied_root);
    claim.publish(false).expect("publish denied project root");
    assert!(!revalidate(&target), "denied root on the original socket");
    claim.record.project_root = root.path().to_path_buf();
    claim.publish(false).expect("restore allowed project root");
    assert!(revalidate(&target), "restored claim on the original socket");

    // Retain the old inode under another name so the filesystem cannot reuse
    // it for the replacement at the same pathname.
    let socket = claim.socket_path().to_path_buf();
    std::fs::rename(&socket, socket.with_extension("old")).expect("retain old socket inode");
    drop(claim);
    let (replacement, server) = spawn_exact_probe_daemon(&root, id, ExactProbeReply::Correlated);
    assert_eq!(replacement.socket_path(), socket);
    let restarted = lookup();
    server.join().expect("replacement exact probe responder");
    assert!(
        revalidate(&restarted),
        "fresh snapshot of the restarted peer"
    );
    assert!(!revalidate(&target), "restart invalidates the old snapshot");
}

/// Ensures a same-session daemon restart cannot reuse an earlier allowed
/// claim/socket snapshot to appear in discovery.
#[test]
fn peer_discovery_rechecks_live_project_root_after_restart() {
    let _serial = TEST_DISCOVERY_SERIAL.lock().expect("discovery serial lock");
    let root = bounded_runtime_root();
    let _override = override_runtime_dir(root.path());
    let id = session("peer-policy-restarted");
    let mut claim = claim_session(Path::new("/srv/allowed"), &id).expect("claim allowed peer");
    claim
        .reclaim_stale_socket()
        .expect("reclaim allowed peer socket");
    let listener = UnixListener::bind(claim.socket_path()).expect("bind restarted peer socket");
    let socket_path = claim.socket_path().to_path_buf();
    claim.publish(true).expect("publish allowed claim snapshot");
    let server_id = id.clone();
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept restarted peer");
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("set restarted peer timeout");
        let reader_stream = stream.try_clone().expect("clone restarted peer stream");
        let mut reader = tau_proto::HarnessInputReader::new(BufReader::new(reader_stream));
        let mut writer = tau_proto::HarnessOutputWriter::new(BufWriter::new(stream));
        assert!(matches!(
            reader.read_message().expect("read restarted peer hello"),
            Some(tau_proto::HarnessInputMessage::Hello(_))
        ));
        std::fs::remove_file(&socket_path).expect("replace restarted peer socket");
        let _replacement =
            UnixListener::bind(&socket_path).expect("bind replacement restarted peer socket");
        writer
            .write_message(&tau_proto::HarnessOutputMessage::SessionAccepted(
                tau_proto::SessionAccepted {
                    session_id: server_id.clone(),
                    harness_protocol_version: Some(tau_proto::PROTOCOL_VERSION),
                },
            ))
            .expect("write restarted peer acceptance");
        writer.flush().expect("flush restarted peer acceptance");
        assert!(
            reader
                .read_message()
                .expect("read post-policy connection state")
                .is_none(),
            "changed live socket must close before peer probing"
        );
    });
    let policy = tau_config::inter_session_policy::InterSessionPolicy {
        permissions: Default::default(),
        review_direct_messages: true,
        outgoing_notice: None,
        incoming_notice: None,
        allow_project_roots: Some(vec![
            tau_config::inter_session_policy::ProjectRootGlob::new("/srv/allowed".to_owned())
                .expect("allowed project-root glob"),
        ]),
        deny_project_roots: None,
    };

    let snapshot = discover_peer_sessions_with_policy(
        None,
        SESSION_DISCOVERY_MAX_RESULTS,
        "",
        DiscoveryCallPermit::try_acquire().expect("discovery permit"),
        &Access::fixture(policy),
    );

    assert!(snapshot.sessions.is_empty());
    assert!(!snapshot.scan_truncated);
    server.join().expect("restarted peer server");
    drop(claim);
}

/// Ensures losing the socket pathname during post-admission revalidation marks
/// discovery incomplete and closes the admitted connection before probing.
#[test]
fn peer_discovery_marks_missing_revalidation_socket_incomplete() {
    let _serial = TEST_DISCOVERY_SERIAL.lock().expect("discovery serial lock");
    let root = bounded_runtime_root();
    let _override = override_runtime_dir(root.path());
    let id = session("peer-revalidation-missing-socket");
    let mut claim = claim_session(root.path(), &id).expect("claim peer");
    claim.reclaim_stale_socket().expect("reclaim peer socket");
    let listener = UnixListener::bind(claim.socket_path()).expect("bind peer socket");
    let socket_path = claim.socket_path().to_path_buf();
    claim.publish(true).expect("publish peer claim");
    let server_id = id.clone();
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept peer probe");
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("set peer read timeout");
        let reader_stream = stream.try_clone().expect("clone peer stream");
        let mut reader = tau_proto::HarnessInputReader::new(BufReader::new(reader_stream));
        let mut writer = tau_proto::HarnessOutputWriter::new(BufWriter::new(stream));
        assert!(matches!(
            reader.read_message().expect("read peer hello"),
            Some(tau_proto::HarnessInputMessage::Hello(_))
        ));
        std::fs::remove_file(socket_path).expect("remove peer socket pathname");
        writer
            .write_message(&tau_proto::HarnessOutputMessage::SessionAccepted(
                tau_proto::SessionAccepted {
                    session_id: server_id,
                    harness_protocol_version: Some(tau_proto::PROTOCOL_VERSION),
                },
            ))
            .expect("write peer acceptance");
        writer.flush().expect("flush peer acceptance");
        assert!(
            reader
                .read_message()
                .expect("read post-acceptance connection state")
                .is_none(),
            "failed revalidation must close before peer probing"
        );
    });

    let snapshot = discover_peer_sessions(
        None,
        SESSION_DISCOVERY_MAX_RESULTS,
        "",
        DiscoveryCallPermit::try_acquire().expect("discovery permit"),
    );

    assert!(snapshot.sessions.is_empty());
    assert!(!snapshot.truncated);
    assert!(snapshot.scan_truncated);
    server.join().expect("peer server");
    drop(claim);
}

/// Ensures an absent claim observed during post-admission revalidation remains
/// a confirmed unavailable target rather than an incomplete discovery scan.
#[test]
fn peer_discovery_treats_absent_revalidation_claim_as_unavailable() {
    let _serial = TEST_DISCOVERY_SERIAL.lock().expect("discovery serial lock");
    let root = bounded_runtime_root();
    let _override = override_runtime_dir(root.path());
    let id = session("peer-revalidation-absent-claim");
    let mut claim = claim_session(root.path(), &id).expect("claim peer");
    claim.reclaim_stale_socket().expect("reclaim peer socket");
    let listener = UnixListener::bind(claim.socket_path()).expect("bind peer socket");
    let claim_path = claim.claim_path.clone();
    claim.publish(true).expect("publish peer claim");
    let server_id = id.clone();
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept peer probe");
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("set peer read timeout");
        let reader_stream = stream.try_clone().expect("clone peer stream");
        let mut reader = tau_proto::HarnessInputReader::new(BufReader::new(reader_stream));
        let mut writer = tau_proto::HarnessOutputWriter::new(BufWriter::new(stream));
        assert!(matches!(
            reader.read_message().expect("read peer hello"),
            Some(tau_proto::HarnessInputMessage::Hello(_))
        ));
        std::fs::remove_file(claim_path).expect("remove peer claim pathname");
        writer
            .write_message(&tau_proto::HarnessOutputMessage::SessionAccepted(
                tau_proto::SessionAccepted {
                    session_id: server_id,
                    harness_protocol_version: Some(tau_proto::PROTOCOL_VERSION),
                },
            ))
            .expect("write peer acceptance");
        writer.flush().expect("flush peer acceptance");
        assert!(
            reader
                .read_message()
                .expect("read post-acceptance connection state")
                .is_none(),
            "absent claim must close before peer probing"
        );
    });

    let snapshot = discover_peer_sessions(
        None,
        SESSION_DISCOVERY_MAX_RESULTS,
        "",
        DiscoveryCallPermit::try_acquire().expect("discovery permit"),
    );

    assert!(snapshot.sessions.is_empty());
    assert!(!snapshot.truncated);
    assert!(!snapshot.scan_truncated);
    server.join().expect("peer server");
    drop(claim);
}

/// Ensures a delay introduced only after exact admission makes the second
/// target capture incomplete within its candidate deadline, not the whole scan.
#[test]
fn peer_discovery_bounds_delayed_revalidation_capture() {
    let _serial = TEST_DISCOVERY_SERIAL.lock().expect("discovery serial lock");
    let root = bounded_runtime_root();
    let _override = override_runtime_dir(root.path());
    assert_eq!(ACTIVE_TARGET_CAPTURE_JOBS.load(Ordering::Acquire), 0);
    TEST_TARGET_CAPTURE_DELAY_STARTED.store(0, Ordering::Release);
    let _delay_cleanup = TargetCaptureDelayCleanup;
    let id = session("peer-delayed-revalidation");
    let mut claim = claim_session(root.path(), &id).expect("claim peer");
    claim.reclaim_stale_socket().expect("reclaim peer socket");
    let listener = UnixListener::bind(claim.socket_path()).expect("bind peer socket");
    claim.publish(true).expect("publish peer claim");
    let server_id = id.clone();
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept peer probe");
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("set peer read timeout");
        let reader_stream = stream.try_clone().expect("clone peer stream");
        let mut reader = tau_proto::HarnessInputReader::new(BufReader::new(reader_stream));
        let mut writer = tau_proto::HarnessOutputWriter::new(BufWriter::new(stream));
        assert!(matches!(
            reader.read_message().expect("read peer hello"),
            Some(tau_proto::HarnessInputMessage::Hello(_))
        ));
        TEST_TARGET_CAPTURE_DELAY_MS.store(500, Ordering::Release);
        writer
            .write_message(&tau_proto::HarnessOutputMessage::SessionAccepted(
                tau_proto::SessionAccepted {
                    session_id: server_id,
                    harness_protocol_version: Some(tau_proto::PROTOCOL_VERSION),
                },
            ))
            .expect("write peer acceptance");
        writer.flush().expect("flush peer acceptance");
        assert!(
            reader
                .read_message()
                .expect("read post-acceptance connection state")
                .is_none(),
            "timed-out revalidation must close before peer probing"
        );
    });
    let started = Instant::now();

    let snapshot = discover_peer_sessions(
        None,
        SESSION_DISCOVERY_MAX_RESULTS,
        "",
        DiscoveryCallPermit::try_acquire().expect("discovery permit"),
    );
    let returned_after = started.elapsed();

    assert_eq!(TEST_TARGET_CAPTURE_DELAY_STARTED.load(Ordering::Acquire), 1);
    assert!(returned_after < Duration::from_secs(1));
    assert!(snapshot.sessions.is_empty());
    assert!(!snapshot.truncated);
    assert!(snapshot.scan_truncated);
    TEST_TARGET_CAPTURE_DELAY_MS.store(0, Ordering::Release);
    wait_for_target_capture_jobs_to_drain(Duration::from_secs(2));
    assert_eq!(ACTIVE_TARGET_CAPTURE_JOBS.load(Ordering::Acquire), 0);
    server.join().expect("peer server");
    drop(claim);
}

/// Claim decoding accepts the exact byte limit and rejects one byte more.
#[test]
fn claim_record_byte_limit_is_inclusive_and_bounded() {
    let root = bounded_runtime_root();
    let _override = override_runtime_dir(root.path());
    let id = session("claim-byte-boundary");
    let mut claim = claim_session(root.path(), &id).expect("claim session");
    let mut record = claim.record.clone();
    record.project_root = "a".repeat(256).into();
    let overhead = tau_proto::encode_message_to_vec(&record)
        .expect("encode claim")
        .len()
        - 256;
    record.project_root = "a".repeat(MAX_CLAIM_BYTES as usize - overhead).into();
    let mut exact = tau_proto::encode_message_to_vec(&record).expect("encode exact claim");
    claim.file.set_len(0).expect("truncate claim");
    claim.file.write_all(&exact).expect("write exact claim");
    claim.file.flush().expect("flush exact claim");
    assert_eq!(
        claim.file.metadata().expect("inspect exact claim").len(),
        MAX_CLAIM_BYTES
    );
    assert_eq!(
        read_claim(&mut claim.file)
            .expect("read exact claim")
            .session_id,
        id
    );

    claim.file.set_len(0).expect("truncate oversized claim");
    claim
        .file
        .seek(SeekFrom::Start(0))
        .expect("rewind oversized claim");
    exact.push(b' ');
    claim.file.write_all(&exact).expect("write oversized claim");
    claim.file.flush().expect("flush oversized claim");
    assert_eq!(
        claim
            .file
            .metadata()
            .expect("inspect oversized claim")
            .len(),
        MAX_CLAIM_BYTES + 1
    );
    assert_eq!(read_claim(&mut claim.file), Err(ClaimReadFailure::TooLarge));
}

/// Strict listing retains useful content-free causes without exposing claim
/// values or serde's value-bearing error messages, and leaves ownership intact.
#[test]
fn strict_claim_listing_reports_safe_read_and_decode_causes() {
    let _serial = TEST_DISCOVERY_SERIAL.lock().expect("discovery serial lock");
    let root = bounded_runtime_root();
    let _override = override_runtime_dir(root.path());
    let id = session("private-claim-sentinel");
    let mut claim = claim_session(root.path(), &id).expect("claim session");
    let base = serde_json::to_value(&claim.record).expect("claim value");
    let mut wrong_type = base.clone();
    wrong_type["peer_entrypoint"] = serde_json::json!("private-value-sentinel");
    let mut missing = base.clone();
    missing
        .as_object_mut()
        .expect("object")
        .remove("session_id");
    let mut invalid_identity = base.clone();
    invalid_identity["session_id"] = serde_json::json!("private/identity-sentinel");
    let mut invalid_len = base.clone();
    invalid_len["socket_prefix_len"] = serde_json::json!(65);
    let mut version = base.clone();
    version["version"] = serde_json::json!(CLAIM_VERSION + 1);
    let cases = [
        (
            tau_proto::encode_message_to_vec(&invalid_len).expect("encode invalid length"),
            ClaimReadFailure::TypedData,
        ),
        (vec![0x1c], ClaimReadFailure::CborSyntax),
        (vec![0xa1], ClaimReadFailure::CborIncomplete),
        (
            tau_proto::encode_message_to_vec(&wrong_type).expect("wrong type"),
            ClaimReadFailure::TypedData,
        ),
        (
            tau_proto::encode_message_to_vec(&missing).expect("missing field"),
            ClaimReadFailure::TypedData,
        ),
        (
            tau_proto::encode_message_to_vec(&invalid_identity).expect("invalid identity"),
            ClaimReadFailure::TypedData,
        ),
        (
            tau_proto::encode_message_to_vec(&version).expect("version"),
            ClaimReadFailure::UnsupportedVersion,
        ),
        (
            vec![b' '; MAX_CLAIM_BYTES as usize + 1],
            ClaimReadFailure::TooLarge,
        ),
    ];
    for (bytes, cause) in cases {
        claim.file.set_len(0).expect("truncate");
        claim.file.rewind().expect("rewind");
        claim
            .file
            .write_all(&bytes)
            .expect("write synthetic record");
        claim.file.flush().expect("flush");
        assert_eq!(read_claim(&mut claim.file), Err(cause));
        let error = list_running_sessions().expect_err("strict listing must reject");
        let rendered = error.to_string();
        assert!(rendered.contains(&cause.to_string()), "{rendered}");
        assert_eq!(
            rendered.contains("after publication grace"),
            cause.is_decode()
        );
        assert!(rendered.contains("claim remains owned"));
        assert!(rendered.contains("discovery stopped conservatively"));
        assert!(rendered.contains("authorized route"));
        for sensitive in [
            "private-",
            id.as_str(),
            root.path().to_str().expect("root"),
            &session_key(&id),
            "line ",
            "column ",
        ] {
            assert!(!rendered.contains(sensitive), "{rendered}");
        }
        let lock_test = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&claim.claim_path)
            .expect("open held claim");
        assert_eq!(
            fs2::FileExt::try_lock_exclusive(&lock_test)
                .expect_err("still owned")
                .kind(),
            io::ErrorKind::WouldBlock
        );
    }
}

/// Ordinary read failures do not masquerade as decode/grace failures, and the
/// total deadline and cancellation remain authoritative over decode retries.
#[test]
fn claim_read_io_deadline_and_cancellation_stay_distinct() {
    let root = bounded_runtime_root();
    let path = root.path().join("synthetic-record");
    let mut file = File::create(&path).expect("write-only file");
    let failure = read_claim(&mut file).expect_err("not readable");
    assert!(matches!(failure, ClaimReadFailure::Read(_)));
    assert_eq!(
        read_contended_claim_until(
            &mut file,
            Instant::now() + Duration::from_secs(1),
            &AtomicBool::new(false)
        ),
        Err(ClaimScanFailure::ReadClaim(failure))
    );
    for (deadline, cancelled) in [
        (Instant::now(), false),
        (Instant::now() + Duration::from_secs(1), true),
    ] {
        assert_eq!(
            read_contended_claim_until(&mut file, deadline, &AtomicBool::new(cancelled)),
            Err(ClaimScanFailure::DeadlineExpired)
        );
    }
    let mut readable = File::open(&path).expect("read empty record");
    assert_eq!(
        read_contended_claim_until(
            &mut readable,
            Instant::now() + Duration::from_millis(10),
            &AtomicBool::new(false),
        ),
        Err(ClaimScanFailure::DeadlineExpired)
    );
}

/// Classifying serde failures must not tighten unknown-field acceptance or
/// loosen rejection of duplicate known fields.
#[test]
fn claim_read_classification_preserves_field_acceptance() {
    let root = bounded_runtime_root();
    let _override = override_runtime_dir(root.path());
    let mut claim = claim_session(root.path(), &session("field-acceptance")).expect("claim");
    let mut extended = serde_json::to_value(&claim.record).expect("record value");
    extended["unknown"] = serde_json::json!({"private-value-sentinel": true});
    let extended = tau_proto::encode_message_to_vec(&extended).expect("extended record");
    claim.file.write_all(&extended).expect("write extended");
    assert_eq!(read_claim(&mut claim.file), Ok(claim.record.clone()));

    for invalid in [
        serde_json::to_vec(&claim.record).expect("old claim"),
        [&extended[..], &[0xf6]].concat(),
    ] {
        claim.file.set_len(0).expect("truncate");
        claim.file.rewind().expect("rewind");
        claim.file.write_all(&invalid).expect("write invalid");
        assert!(read_claim(&mut claim.file).is_err());
    }

    let mut duplicate = tau_proto::encode_message_to_vec(&claim.record).expect("record");
    duplicate[0] += 1; // One more map entry.
    duplicate.extend_from_slice(b"\x6fpeer_entrypoint\xf4");
    claim.file.set_len(0).expect("truncate");
    claim.file.rewind().expect("rewind");
    claim.file.write_all(&duplicate).expect("write duplicate");
    assert_eq!(
        read_claim(&mut claim.file),
        Err(ClaimReadFailure::TypedData)
    );
}

/// Thread-scoped runtime overrides remain independent across overlapping
/// embedded operations.
#[test]
fn scoped_runtime_directories_do_not_cross_concurrent_threads() {
    let first = bounded_runtime_root();
    let second = bounded_runtime_root();
    let first_path = first.path().to_path_buf();
    let second_path = second.path().to_path_buf();
    let barrier = Arc::new(Barrier::new(2));
    let threads = [first_path.clone(), second_path.clone()].map(|path| {
        let barrier = Arc::clone(&barrier);
        std::thread::spawn(move || {
            with_runtime_dir(Some(&path), || {
                barrier.wait();
                assert_eq!(root_runtime_dir(), path.join("tau"));
                prepare_harnesses_dir().expect("prepare scoped runtime");
                assert!(claims_dir().starts_with(&path));
            });
        })
    });
    for thread in threads {
        thread.join().expect("runtime scope");
    }
    assert_ne!(first_path, second_path);
}

/// Runtime coordination directories are private and a symlink at the authority
/// boundary is rejected rather than followed.
#[test]
fn runtime_directories_are_private_and_reject_symlink_authority() {
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    let root = bounded_runtime_root();
    let _override = override_runtime_dir(root.path());
    let harnesses = prepare_harnesses_dir().expect("prepare runtime");
    for path in [harnesses.clone(), claims_dir(), sockets_dir()] {
        assert_eq!(
            std::fs::metadata(path)
                .expect("runtime metadata")
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }

    std::fs::remove_dir_all(&harnesses).expect("remove harness directory");
    let target = root.path().join("symlink-target");
    std::fs::create_dir(&target).expect("create symlink target");
    symlink(&target, &harnesses).expect("install harness symlink");
    assert_eq!(
        prepare_harnesses_dir()
            .expect_err("symlink authority must fail")
            .kind(),
        io::ErrorKind::PermissionDenied
    );
}

/// Runtime setup failures must identify the failed operation and exact path
/// while retaining the underlying operating-system error in the source chain.
#[test]
fn runtime_directory_failures_retain_path_and_source_context() {
    use std::error::Error as _;

    let root = bounded_runtime_root();
    let blocked_parent = root.path().join("not-a-directory");
    std::fs::write(&blocked_parent, b"block runtime creation").expect("create blocking file");
    let _override = override_runtime_dir(&blocked_parent);

    let error = prepare_harnesses_dir().expect_err("runtime creation below a file must fail");
    let runtime_root = blocked_parent.join("tau");
    let diagnostic = error.to_string();
    assert_eq!(error.kind(), io::ErrorKind::NotADirectory);
    assert!(
        diagnostic.contains("failed to create runtime directory"),
        "{diagnostic}"
    );
    assert!(
        diagnostic.contains(&runtime_root.display().to_string()),
        "{diagnostic}"
    );
    let source = error
        .source()
        .expect("operating-system source")
        .downcast_ref::<io::Error>()
        .expect("source remains an I/O error");
    assert_eq!(source.kind(), io::ErrorKind::NotADirectory);
    assert_eq!(source.raw_os_error(), Some(libc::ENOTDIR));
}
#[test]
fn child_socket_path_obeys_platform_xdg_runtime_dir_selection() {
    let session = tau_proto::SessionId::parse("runtime-test").expect("session ID");
    let xdg = PathBuf::from("/tmp/xdg");
    let socket = session_socket_path_with_xdg(xdg.clone(), &session);
    if cfg!(any(target_os = "macos", target_os = "ios")) {
        let default = PathBuf::from(format!("/tmp/tau-{}", current_euid()));
        assert!(socket.starts_with(default));
    } else {
        assert!(socket.starts_with(xdg.join("tau")));
    }
    let relative = session_socket_path_with_xdg(PathBuf::from("relative"), &session);
    assert!(relative.starts_with(format!("/tmp/tau-{}", current_euid())));
}
