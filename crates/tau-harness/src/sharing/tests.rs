use std::os::unix::fs::{PermissionsExt, symlink};

use tau_config::settings::{HarnessSettings, Sharing, standard_state_dir};

use super::*;

fn install(path: &Path, bytes: &str) -> io::Result<()> {
    fs::write(path, bytes)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o400))?;
    Ok(())
}

// RFC 8032 test 1.
const SEED: &str = "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60";
const PUBLIC: &str = "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";

#[test]
fn sharing_checks_opened_agenix_target_and_exact_encoding() -> io::Result<()> {
    let temp = tempfile::tempdir()?;
    let key = temp.path().join("identity");
    let link = temp.path().join("current");
    symlink(&key, &link)?;
    assert!(sharing_public_id(&link).is_err());
    assert!(sharing_public_id(temp.path()).is_err());
    for bad in [
        SEED.to_uppercase(),
        format!("{SEED}\n\n"),
        format!("{SEED}\r\n"),
        SEED[..63].into(),
        "g".repeat(64),
    ] {
        install(&key, &bad)?;
        let err = sharing_public_id(&link)
            .expect_err("invalid encoding")
            .to_string();
        assert!(!err.contains(&bad));
        fs::remove_file(&key)?;
    }
    install(&key, &format!("{SEED}\n"))?;
    assert_eq!(sharing_public_id(&link)?, PUBLIC);
    fs::set_permissions(&key, fs::Permissions::from_mode(0o440))?;
    assert!(sharing_public_id(&link).is_err());
    Ok(())
}

#[test]
fn sharing_only_reads_credentials_for_standard_local_persistent_root() -> io::Result<()> {
    let temp = tempfile::tempdir()?;
    let root = standard_state_dir().expect("state root");
    let mut startup = HarnessSettings::built_in().startup;
    assert!(validate_startup(&startup, &root, false)?.is_none());
    let identity = temp.path().join("identity");
    let group = temp.path().join("group");
    let peer = SecretKey::from_bytes(&[1; 32]).public().to_string();
    startup.sharing = Some(Sharing {
        identity_file: identity.clone(),
        group_key_file: group.clone(),
        members: [peer, PUBLIC.to_owned()].into(),
    });
    assert!(validate_startup(&startup, temp.path(), false)?.is_none());
    assert!(validate_startup(&startup, &root, true)?.is_none());
    startup.use_forwarded_blobs = true;
    assert!(validate_startup(&startup, &root, false)?.is_none());
    startup.use_forwarded_blobs = false;
    let check = |startup: &HarnessStartup| validate_startup(startup, &root, false);
    assert!(check(&startup).is_err());
    install(&identity, SEED)?;
    assert!(check(&startup).is_err());
    install(&group, SEED)?;
    assert!(check(&startup).is_err());
    fs::remove_file(&group)?;
    install(&group, &"42".repeat(32))?;
    check(&startup)?;
    let members = &mut startup.sharing.as_mut().expect("configured").members;
    members.remove(PUBLIC);
    members.insert(SecretKey::from_bytes(&[2; 32]).public().to_string());
    assert!(check(&startup).is_err());
    startup.sharing.as_mut().expect("configured").members = [PUBLIC.into(), "00".repeat(32)].into();
    assert!(check(&startup).is_err());
    Ok(())
}

fn plan(root: &Path, own: u8) -> io::Result<Plan> {
    let settings = Sharing {
        identity_file: root.join("id"),
        group_key_file: root.join("group"),
        members: [own, 3 - own]
            .map(|n| SecretKey::from_bytes(&[n; 32]).public().to_string())
            .into(),
    };
    Ok(Plan {
        credentials: validate_credentials(&settings)?,
        settings,
    })
}

#[test]
fn sharing_child() -> io::Result<()> {
    if std::env::var_os(lease::LAUNCH).is_some() {
        run_sharing_worker()?;
    }
    Ok(())
}

#[test]
fn sharing_first_parent() -> io::Result<()> {
    let Some(root) = std::env::var_os("TAU_TEST_FIRST_PARENT") else {
        return Ok(());
    };
    let root = Path::new(&root);
    let _lease = plan(root, 1)?.start(root, root, Default::default())?;
    fs::write(root.join("ready"), [])?;
    std::thread::sleep(std::time::Duration::from_secs(20));
    Ok(())
}

#[cfg(target_os = "linux")]
fn eventually(mut check: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
    while !check() {
        assert!(
            std::time::Instant::now() < deadline,
            "sharing transition timed out"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[test]
#[cfg(target_os = "linux")]
fn sharing_election_lease_loss_and_recovery() -> io::Result<()> {
    use std::os::unix::net::UnixStream;
    use std::process::Command;

    use rustix::process::{Pid, Signal, kill_process};
    let tmp = tempfile::tempdir_in("/tmp")?;
    let a = tmp.path().join("a");
    let b = tmp.path().join("b");
    for (n, root) in [(1, &a), (2, &b)] {
        fs::create_dir(root)?;
        install(&root.join("id"), &format!("{n:02x}").repeat(32))?;
        install(&root.join("group"), &"42".repeat(32))?;
    }
    let mut first = Command::new(std::env::current_exe()?)
        .args(["--exact", "sharing::tests::sharing_first_parent"])
        .env("TAU_TEST_FIRST_PARENT", &a)
        .spawn()?;
    eventually(|| a.join("ready").exists());
    let second = plan(&a, 1)?.start(&a, &a, Default::default())?;
    let original = second.generation.borrow().expect("lease");
    let socket = second.socket.clone();
    let pid = || -> io::Result<Pid> {
        let stream = UnixStream::connect(&socket)?;
        let stream = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .build()?
            .block_on(async {
                stream.set_nonblocking(true)?;
                tokio::net::UnixStream::from_std(stream)
            })?;
        Ok(Pid::from_raw(stream.peer_cred()?.pid().expect("linux pid")).expect("worker pid"))
    };
    let old = pid()?;
    first.kill()?;
    first.wait()?;
    let third = plan(&a, 1)?.start(&a, &a, Default::default())?;
    assert_eq!(pid()?, old);
    let limits = tau_proto::BlobLimits {
        stored_bytes: tau_proto::BlobSize::new(1024).expect("small"),
        ..Default::default()
    };
    assert!(plan(&a, 1)?.start(&a, &a, limits).is_err());
    let conflict = plan(&a, 1)?
        .start(&a, &b, Default::default())
        .err()
        .expect("different runtime");
    assert_eq!(conflict.kind(), io::ErrorKind::AddrInUse);

    // A new standard root and a fresh agenix generation must not start a
    // second endpoint with the same identity, even at a different runtime.
    let clone = tmp.path().join("clone");
    fs::create_dir(&clone)?;
    fs::copy(a.join("group"), clone.join("group"))?;
    fs::hard_link(a.join("id"), clone.join("id"))?;
    assert!(
        plan(&clone, 1)?
            .start(&clone, &b, Default::default())
            .is_err()
    );
    fs::remove_file(clone.join("id"))?;
    fs::copy(a.join("id"), clone.join("id"))?;
    assert!(
        plan(&clone, 1)?
            .start(&clone, &b, Default::default())
            .is_err()
    );

    let (one, two) = std::thread::scope(|s| {
        let join = || plan(&b, 2)?.start(&b, &a, Default::default());
        let x = s.spawn(join);
        (join(), x.join().expect("concurrent startup"))
    });
    let (one, two) = (one?, two?);
    assert_eq!(one.socket, two.socket);
    assert_ne!(*one.generation.borrow(), *two.generation.borrow());
    kill_process(old, Signal::Kill)?;
    eventually(|| second.generation.borrow().is_some_and(|id| id != original));
    assert_ne!(pid()?, old);
    // A late data request cannot borrow a successor control lease.
    {
        use std::io::Write;
        let mut late = UnixStream::connect(&socket)?;
        late.set_read_timeout(Some(std::time::Duration::from_secs(2)))?;
        late.write_all(lease::VERSION)?;
        late.write_all(&[1])?;
        late.write_all(&original)?;
        late.write_all(&[1; 33])?;
        assert_eq!(late.read(&mut [0])?, 0);
    }
    drop((second, third));
    eventually(|| !socket.exists());
    let other = one.socket.clone();
    assert!(other.exists());
    drop((one, two));
    eventually(|| !other.exists());
    Ok(())
}
