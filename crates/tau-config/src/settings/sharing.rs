use std::collections::BTreeSet;
use std::path::PathBuf;

use serde::Deserialize;
use serde::de::Error as _;

/// Operator-provisioned membership of the standard state root.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sharing {
    /// Exact configured extension instances allowed to mint socket
    /// capabilities.
    #[serde(default)]
    pub socket_publish: BTreeSet<tau_proto::ExtensionName>,
    /// Exact configured extension instances allowed to attach by bearer.
    #[serde(default)]
    pub socket_connect: BTreeSet<tau_proto::ExtensionName>,
    /// File containing this root's independent Iroh identity seed.
    #[serde(deserialize_with = "absolute_path")]
    pub identity_file: PathBuf,
    /// Public key of the fleet certificate authority.
    #[serde(deserialize_with = "ca_root")]
    pub ca_root: String,
    /// Public certificate for the configured endpoint.
    #[serde(deserialize_with = "certificate_path")]
    pub certificate_file: PathBuf,
    /// File containing the fleet's shared authentication key.
    #[serde(deserialize_with = "absolute_path")]
    pub group_key_file: PathBuf,
    /// Public endpoint IDs including this root, verified at harness startup.
    #[serde(deserialize_with = "roster")]
    pub members: BTreeSet<String>,
}

fn absolute_path<'de, D: serde::Deserializer<'de>>(d: D) -> Result<PathBuf, D::Error> {
    let path = PathBuf::deserialize(d)?;
    if !path.is_absolute() || path.starts_with("/nix/store") {
        return Err(D::Error::custom(
            "sharing requires absolute secret paths outside the Nix store",
        ));
    }
    Ok(path)
}

fn certificate_path<'de, D: serde::Deserializer<'de>>(d: D) -> Result<PathBuf, D::Error> {
    let path = PathBuf::deserialize(d)?;
    if !path.is_absolute() {
        return Err(D::Error::custom(
            "sharing.certificate_file must be absolute",
        ));
    }
    Ok(path)
}

fn public_key(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn ca_root<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let id = String::deserialize(d)?;
    if !public_key(&id) {
        return Err(D::Error::custom(
            "sharing.ca_root requires 64 lowercase hex digits",
        ));
    }
    Ok(id)
}

fn roster<'de, D: serde::Deserializer<'de>>(d: D) -> Result<BTreeSet<String>, D::Error> {
    let ids = Vec::<String>::deserialize(d)?;
    if !(2..=16).contains(&ids.len()) {
        return Err(D::Error::custom(
            "sharing.members requires 2 to 16 endpoints",
        ));
    }
    let mut roster = BTreeSet::new();
    for id in ids {
        if !public_key(&id) {
            return Err(D::Error::custom(
                "sharing.members requires 64 lowercase hex digits per endpoint",
            ));
        }
        if !roster.insert(id) {
            return Err(D::Error::custom("duplicate sharing.members endpoint"));
        }
    }
    Ok(roster)
}
