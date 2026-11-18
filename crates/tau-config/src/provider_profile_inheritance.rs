//! Credential-free, shallow inheritance for built-in provider profiles.

use std::borrow::Cow;
use std::collections::BTreeSet;

use serde_json::{Map, Value};
use tau_proto::ProviderName;

use crate::provider_settings::{
    MAX_PROVIDER_PROFILE_FILE_BYTES, MAX_PROVIDER_PROFILE_SNAPSHOT_BYTES,
};

#[cfg(test)]
mod tests;

/// Maximum number of parent links, limiting repeated traversal of long chains.
const MAX_PARENT_LINKS: usize = 32;

/// Closed inheritance errors; none can reveal raw profile values.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProfileInheritanceError {
    /// One of the profile files is not valid JSON.
    InvalidJson,
    /// A profile is not a JSON object.
    NotObject,
    /// `inherits` is not one valid provider name.
    InvalidParent,
    /// The named profile is unavailable from the permitted source.
    MissingParent,
    /// A profile repeats in its own ancestry.
    Cycle,
    /// A chain exceeds the bounded settings snapshot.
    TooLarge,
    /// Inheritance was requested from a state-owned profile.
    StateProfile,
}

impl std::fmt::Display for ProfileInheritanceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::InvalidJson => "settings are not valid JSON",
            Self::NotObject => "settings must be an object",
            Self::InvalidParent => "inherits must name one provider profile",
            Self::MissingParent => "inherited provider profile is missing from config",
            Self::Cycle => "provider profile inheritance contains a cycle",
            Self::TooLarge => "provider profile inheritance exceeds settings limits",
            Self::StateProfile => "provider profile inheritance is only available in config",
        })
    }
}

impl std::error::Error for ProfileInheritanceError {}

/// Returns `true` if a JSON object declares `inherits`, including invalid
/// declarations.
pub fn has_provider_profile_parent(contents: &[u8]) -> bool {
    serde_json::from_slice::<Map<String, Value>>(contents)
        .is_ok_and(|obj| obj.contains_key("inherits"))
}

/// Returns the validated parent name, ignoring unreadable or malformed
/// declarations.
pub fn declared_provider_profile_parent(contents: &[u8]) -> Option<ProviderName> {
    take_parent(&mut profile_object(contents).ok()?)
        .ok()
        .flatten()
}

/// Resolves omitted top-level fields using only the supplied named-parent
/// lookup.
///
/// The selected profile owns its credential reference, regardless of endpoint.
/// Ancestors must still be validated independently when activating a snapshot.
/// Standalone bytes are returned unchanged. The caller must limit the lookup to
/// config-owned profiles of the same extension instance.
pub fn resolve_provider_profile<'a>(
    name: &ProviderName,
    contents: &'a [u8],
    mut load_parent: impl FnMut(&ProviderName) -> Result<Cow<'a, [u8]>, ProfileInheritanceError>,
) -> Result<Cow<'a, [u8]>, ProfileInheritanceError> {
    let mut resolved = profile_object(contents)?;
    let Some(mut parent) = take_parent(&mut resolved)? else {
        return Ok(Cow::Borrowed(contents));
    };
    let mut seen = BTreeSet::from([name.clone()]);
    let mut total = contents.len() as u64;
    loop {
        if !seen.insert(parent.clone()) {
            return Err(ProfileInheritanceError::Cycle);
        }
        if seen.len() > MAX_PARENT_LINKS + 1 {
            return Err(ProfileInheritanceError::TooLarge);
        }
        let bytes = load_parent(&parent)?;
        total = total.saturating_add(bytes.len() as u64);
        if MAX_PROVIDER_PROFILE_SNAPSHOT_BYTES < total {
            return Err(ProfileInheritanceError::TooLarge);
        }
        let mut object = profile_object(&bytes)?;
        let next = take_parent(&mut object)?;
        for (key, value) in object {
            if !matches!(
                key.as_str(),
                "credential" | "auth" | "api_key" | "api_key_secret"
            ) {
                resolved.entry(key).or_insert(value);
            }
        }
        let Some(next) = next else { break };
        parent = next;
    }
    // A JSON Value built by parsing JSON cannot contain a serialization error.
    let bytes = serde_json::to_vec(&resolved).expect("parsed JSON object serializes");
    if bytes.len() as u64 > MAX_PROVIDER_PROFILE_FILE_BYTES {
        return Err(ProfileInheritanceError::TooLarge);
    }
    Ok(Cow::Owned(bytes))
}

fn profile_object(bytes: &[u8]) -> Result<Map<String, Value>, ProfileInheritanceError> {
    match serde_json::from_slice(bytes).map_err(|_| ProfileInheritanceError::InvalidJson)? {
        Value::Object(object) => Ok(object),
        _ => Err(ProfileInheritanceError::NotObject),
    }
}

fn take_parent(
    object: &mut Map<String, Value>,
) -> Result<Option<ProviderName>, ProfileInheritanceError> {
    match object.remove("inherits") {
        None => Ok(None),
        Some(Value::String(name)) => ProviderName::try_new(name)
            .map(Some)
            .map_err(|_| ProfileInheritanceError::InvalidParent),
        _ => Err(ProfileInheritanceError::InvalidParent),
    }
}
