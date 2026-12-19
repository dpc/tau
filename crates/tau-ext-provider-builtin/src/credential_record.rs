//! Opaque version-zero provider credential records.

mod api_key;
mod chatgpt_oauth;

pub(crate) use api_key::ApiKeyCredential;
pub(crate) use chatgpt_oauth::ChatGptOAuthCredential;
use tau_client::ExtensionDataRpcError;
use tau_proto::{ExtensionDataErrorKind, ExtensionDataRequestOp, ExtensionDataValue};
use tau_provider::credential_codec;

use crate::{
    ChatGptPlanCredential, GrokCredential, ProviderCredentialReference, ProviderCredentialSlot,
};

/// Validate against the referenced slot before replacing any legacy bytes.
fn convert(slot: ProviderCredentialSlot, bytes: &[u8]) -> Option<Vec<u8>> {
    match slot {
        ProviderCredentialSlot::OAuth => credential_codec::encode(
            &credential_codec::inspect::<ChatGptOAuthCredential>(bytes).ok()?,
        )
        .ok(),
        ProviderCredentialSlot::ApiKey => {
            credential_codec::encode(&credential_codec::inspect::<ApiKeyCredential>(bytes).ok()?)
                .ok()
        }
        ProviderCredentialSlot::GrokOAuth => Some(GrokCredential::inspect(bytes).ok()?.encode()),
        ProviderCredentialSlot::ChatGptPlan => {
            ChatGptPlanCredential::inspect(bytes).ok()?.encode().ok()
        }
    }
}

/// Convert during synchronous hydration only. A refresh must start from the
/// published CBOR generation: a competing format-only CAS could otherwise
/// discard the result of a single-use refresh token exchange.
pub(super) fn read_for_hydration(
    reference: &ProviderCredentialReference,
    mut request: impl FnMut(ExtensionDataRequestOp) -> Result<ExtensionDataValue, ExtensionDataRpcError>,
) -> Result<ExtensionDataValue, ExtensionDataRpcError> {
    let read = || ExtensionDataRequestOp::ReadFile {
        path: reference.path().clone(),
    };
    let current = request(read())?;
    let ExtensionDataValue::ReadFile { contents } = &current else {
        return Ok(current);
    };
    if !credential_codec::is_legacy(contents) {
        return Ok(current);
    }
    let Some(replacement) = convert(reference.slot(), contents) else {
        // The normal CBOR-only reader rejects invalid legacy records.
        return Ok(current);
    };
    match request(ExtensionDataRequestOp::CompareAndSwapFile {
        path: reference.path().clone(),
        expected_generation: blake3::hash(contents).to_hex().to_string(),
        contents: replacement.clone(),
    }) {
        Ok(ExtensionDataValue::CompareAndSwapFile) => Ok(ExtensionDataValue::ReadFile {
            contents: replacement,
        }),
        Err(ExtensionDataRpcError::Harness {
            kind: ExtensionDataErrorKind::GenerationMismatch,
            ..
        }) => request(read()),
        // NotFound can also come from publication or sync. Only a confirmed
        // deletion warrants a login prompt; visible bytes cannot prove
        // durability.
        Err(error)
            if crate::credential_record_is_missing(&error)
                && request(read()).is_err_and(|e| crate::credential_record_is_missing(&e)) =>
        {
            Err(error)
        }
        _ => Err(ExtensionDataRpcError::Harness {
            kind: ExtensionDataErrorKind::Io,
            message: "credential storage unavailable".into(),
        }),
    }
}
