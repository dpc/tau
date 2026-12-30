//! Lease-based sharing. Never pass secret bytes through config or
//! diagnostics.
mod broker;
pub(crate) mod client;
pub(crate) use client::Client;
mod fetch_error;
mod lease;
mod transport;
mod worker;
use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::time::Duration;

use iroh::{EndpointId, SecretKey};
pub(crate) use lease::Lease;
use tau_config::settings::HarnessStartup;
pub use worker::run_sharing_worker;
use zeroize::Zeroizing;

/// Derive only the public endpoint ID, independently of config or session
/// startup.
pub fn sharing_public_id(path: &Path) -> io::Result<String> {
    let seed = read_key(path, "sharing.identity_file")?;
    Ok(SecretKey::from_bytes(&seed).public().to_string())
}

/// Fetch one confirmed local miss for standalone download. Call outside Tokio;
/// success means the caller should reopen and verify the local original.
pub fn fetch_shared_blob(
    root: &Path,
    settings: &tau_config::settings::HarnessSettings,
    key: &tau_proto::BlobKey,
) -> io::Result<()> {
    let Some(plan) = validate_startup(&settings.startup, root, false)? else {
        return Err(io::Error::other(tau_proto::BlobError::NotFound));
    };
    let lease = plan.start_for(
        root,
        &crate::runtime_dir::prepare_harnesses_dir()?,
        settings.blob_limits,
        lease::Mode::Fetch,
    )?;
    lease.fetch_once(key)
}

pub(crate) fn validate_startup(
    startup: &HarnessStartup,
    root: &Path,
    memory_only: bool,
) -> io::Result<Option<Plan>> {
    let Some(sharing) = startup.sharing.as_ref() else {
        return Ok(None);
    };
    if memory_only
        || startup.use_forwarded_blobs
        || tau_config::settings::standard_state_dir().as_deref() != Some(root)
    {
        return Ok(None);
    }
    Ok(Some(Plan {
        settings: sharing.clone(),
        credentials: validate_credentials(sharing)?,
    }))
}

/// A validated startup snapshot, consumed when the state root exists.
pub(crate) struct Plan {
    settings: tau_config::settings::Sharing,
    credentials: Credentials,
}

struct Credentials {
    /// Pinned fleet issuer, independent of the membership roster.
    ca_root: EndpointId,
    /// Public bytes sent alongside the group proof.
    certificate: Vec<u8>,
    /// Verified interval of the local certificate in Unix seconds.
    validity: std::ops::Range<u64>,
    /// Optional per-fixture transport clock; production always uses wall time.
    #[cfg(test)]
    clock: transport::ValidityClock,
    identity: SecretKey,
    group: Zeroizing<[u8; 32]>,
    peers: Vec<EndpointId>,
}

fn validate_credentials(sharing: &tau_config::settings::Sharing) -> io::Result<Credentials> {
    let seed = read_key(&sharing.identity_file, "sharing.identity_file")?;
    let group = read_key(&sharing.group_key_file, "sharing.group_key_file")?;
    if seed == group {
        return Err(io::Error::other(
            "sharing requires distinct identity and group keys",
        ));
    }
    let own = SecretKey::from_bytes(&seed).public();
    let mut peers = Vec::new();
    for member in &sharing.members {
        let id = member
            .parse::<EndpointId>()
            .map_err(|_| io::Error::other("invalid sharing.members endpoint"))?;
        if id != own {
            peers.push(id);
        }
        if id.as_verifying_key().is_weak() {
            return Err(io::Error::other("weak sharing.members endpoint"));
        }
    }
    if !sharing.members.contains(&own.to_string()) {
        return Err(io::Error::other(
            "sharing.members must include the local public ID",
        ));
    }
    let ca_root = sharing
        .ca_root
        .parse::<EndpointId>()
        .ok()
        .filter(|id| !id.as_verifying_key().is_weak())
        .ok_or_else(|| io::Error::other("invalid sharing.ca_root"))?;
    let certificate = read_certificate(&sharing.certificate_file)
        .map_err(|e| io::Error::new(e.kind(), format!("sharing.certificate_file: {e}")))?;
    let local = iroh_ca_dpc::verify(&certificate, ca_root, own)
        .map_err(|e| io::Error::other(format!("sharing.certificate_file: {e}")))?;
    Ok(Credentials {
        ca_root,
        certificate,
        validity: local.valid_from()..local.expires(),
        #[cfg(test)]
        clock: Default::default(),
        identity: SecretKey::from_bytes(&seed),
        group,
        peers,
    })
}

fn read_certificate(path: &Path) -> io::Result<Vec<u8>> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("expected a regular file"));
    }
    let mut text = String::new();
    file.take((2 * iroh_ca_dpc::MAX_CERT_LEN + 2) as u64)
        .read_to_string(&mut text)?;
    iroh_ca_dpc::decode_hex(text.strip_suffix('\n').unwrap_or(&text)).map_err(io::Error::other)
}

fn read_key(path: &Path, field: &str) -> io::Result<Zeroizing<[u8; 32]>> {
    read_private_key(path).map_err(|e| io::Error::new(e.kind(), format!("{field}: {e}")))
}

fn read_private_key(path: &Path) -> io::Result<Zeroizing<[u8; 32]>> {
    if !path.is_absolute() {
        return Err(io::Error::other("expected an absolute private path"));
    }
    let path = path.canonicalize()?;
    if path.starts_with("/nix/store") {
        return Err(io::Error::other(
            "expected an absolute private path outside the Nix store",
        ));
    }
    // Follow the trusted agenix generation symlink. Check the opened inode,
    // and bound actual reads even if size changed during rotation.
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.uid() != crate::runtime_dir::current_euid()
        || meta.mode() & 0o077 != 0
    {
        return Err(io::Error::other(
            "expected a private regular file owned by the current user",
        ));
    }
    let mut bytes = Zeroizing::new(Vec::with_capacity(66));
    file.take(66).read_to_end(&mut bytes)?;
    let hex = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
    if hex.len() != 64 || hex.iter().any(u8::is_ascii_uppercase) {
        return Err(invalid_key());
    }
    let mut key = Zeroizing::new([0; 32]);
    for (out, pair) in key.iter_mut().zip(hex.as_chunks::<2>().0) {
        let digit = |byte: u8| (byte as char).to_digit(16).ok_or_else(invalid_key);
        *out = (digit(pair[0])? * 16 + digit(pair[1])?) as u8;
    }
    Ok(key)
}

fn invalid_key() -> io::Error {
    io::Error::other("expected 64 lowercase hex digits with optional trailing LF")
}

#[cfg(test)]
mod tests;

#[cfg(all(test, target_os = "linux"))]
pub(crate) use tests::{eventually, loopback_pair};

// Reserve a catalog scan for the final local retry before the projecting
// shell stops waiting. The socket frame has its own, longer deadline.
const TRANSFER: Duration =
    tau_client::blob_socket::REPLY_TIMEOUT.saturating_sub(Duration::from_secs(2));
