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
    validate_startup(&startup, &root, false)?;
    let identity = temp.path().join("identity");
    let group = temp.path().join("group");
    let peer = SecretKey::from_bytes(&[1; 32]).public().to_string();
    startup.sharing = Some(Sharing {
        identity_file: identity.clone(),
        group_key_file: group.clone(),
        members: [peer, PUBLIC.to_owned()].into(),
    });
    validate_startup(&startup, temp.path(), false)?;
    validate_startup(&startup, &root, true)?;
    startup.use_forwarded_blobs = true;
    validate_startup(&startup, &root, false)?;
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
