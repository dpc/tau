//! Keep recovery authority and its optional identity proof together in Rust,
//! while older subscribers see the existing disposition and ignore the proof.
use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::ContextRecoveryDisposition;

#[derive(Serialize, Deserialize)]
struct Fields {
    #[serde(default, skip_serializing_if = "ContextRecoveryDisposition::is_none")]
    recovery_disposition: ContextRecoveryDisposition,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    oversized_delivery_input_digest: Option<[u8; 32]>,
}

pub(super) fn serialize<S: Serializer>(
    value: &ContextRecoveryDisposition,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    Fields {
        recovery_disposition: value.without_delivery_digest(),
        oversized_delivery_input_digest: match value {
            ContextRecoveryDisposition::OversizedDeliveryCompactionPlanned(digest) => Some(*digest),
            _ => None,
        },
    }
    .serialize(serializer)
}

pub(super) fn deserialize<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<ContextRecoveryDisposition, D::Error> {
    let fields = Fields::deserialize(deserializer)?;
    match (
        fields.recovery_disposition,
        fields.oversized_delivery_input_digest,
    ) {
        (ContextRecoveryDisposition::ReactiveCompactionPlanned, Some(digest)) => {
            Ok(ContextRecoveryDisposition::OversizedDeliveryCompactionPlanned(digest))
        }
        (disposition, None) => Ok(disposition),
        _ => Err(D::Error::custom(
            "oversized delivery proof requires planned context recovery",
        )),
    }
}
