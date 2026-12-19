//! Synthetic Secret storage across startup, rotation and competing writers.
use serde_json::json;
use tau_client::ExtensionDataRpcError;
use tau_proto::{
    ExtensionDataErrorKind as Kind, ExtensionDataRequestOp as Op, ExtensionDataValue as Value,
};
use tau_provider::credential_codec::{decode, encode};

use super::*;
use crate::credential_record::read_for_hydration;

fn legacy_key() -> Vec<u8> {
    br#"  {"version":0,"kind":"api_key","value":"secret-canary"}"#.to_vec()
}

fn rpc_error(kind: Kind) -> ExtensionDataRpcError {
    ExtensionDataRpcError::Harness {
        kind,
        message: "private-canary".into(),
    }
}

#[test]
fn credential_conversion_retains_all_slots_including_signed_out_registration() {
    use ProviderCredentialSlot::*;
    for (slot, record) in [
        (
            ApiKey,
            json!({"version":0,"kind":"api_key","value":"synthetic"}),
        ),
        (
            OAuth,
            json!({"version":0,"kind":"chatgpt_oauth","access_token":"a","refresh_token":"r","expires_at_ms":u64::MAX,"account_id":"fixture"}),
        ),
        (
            GrokOAuth,
            json!({"version":0,"kind":"grok_oauth","access_token":"a","refresh_token":"r","expires_at_ms":null,"subject":"fixture"}),
        ),
        (
            ChatGptPlan,
            json!({"version":0,"client_id":"oaiapp_fixture","subject":"fixture","email":null,"scopes":[],"access_token":null,"refresh_token":null,"id_token":null,"expires_at_ms":0}),
        ),
    ] {
        let reference =
            ProviderCredentialReference::new(ProviderCredentialIdentity::random(), slot, None)
                .expect("reference");
        let mut stored = serde_json::to_vec_pretty(&record).expect("legacy record");
        let original = blake3::hash(&stored);
        let mut writes = 0;
        for _ in 0..2 {
            let result = read_for_hydration(&reference, |op| match op {
                Op::ReadFile { path } => {
                    assert_eq!(&path, reference.path());
                    Ok(Value::ReadFile {
                        contents: stored.clone(),
                    })
                }
                Op::CompareAndSwapFile {
                    path,
                    expected_generation,
                    contents,
                } => {
                    assert_eq!(&path, reference.path());
                    assert_eq!(expected_generation, original.to_hex().to_string());
                    writes += 1;
                    stored = contents;
                    Ok(Value::CompareAndSwapFile)
                }
                _ => panic!("unexpected storage operation"),
            })
            .expect("hydration");
            let Value::ReadFile { contents } = result else {
                panic!("read result")
            };
            assert_eq!(contents, stored);
            assert_eq!(
                decode::<serde_json::Value>(&contents).expect("CBOR"),
                record
            );
        }
        assert_eq!(writes, 1);
    }
}

#[test]
fn credential_hydration_observes_only_published_generations() {
    let provider = ProviderName::new("deepseek");
    let winner =
        encode(&json!({"version":0,"kind":"api_key","value":"new-login"})).expect("replacement");
    for (failure, deleted) in [
        (None, false),
        (Some(Kind::GenerationMismatch), false),
        (Some(Kind::GenerationMismatch), true),
        (Some(Kind::Io), false),
    ] {
        let mut profiles = try_load_settings_profiles(vec![(
            provider.clone(),
            configured_chat_completions_settings("deepseek", json!({})),
        )])
        .expect("settings");
        let mut stored = legacy_key();
        let mut reads = 0;
        let observations = hydrate_profile_credentials_with(&mut profiles, |reference| {
            read_for_hydration(reference, |op| match op {
                Op::ReadFile { .. } => {
                    reads += 1;
                    if deleted && reads == 2 {
                        return Err(rpc_error(Kind::NotFound));
                    }
                    Ok(Value::ReadFile {
                        contents: stored.clone(),
                    })
                }
                Op::CompareAndSwapFile { contents, .. } => {
                    if let Some(kind) = failure.clone() {
                        if kind == Kind::GenerationMismatch {
                            stored = winner.clone();
                        }
                        return Err(rpc_error(kind));
                    }
                    stored = contents;
                    Ok(Value::CompareAndSwapFile)
                }
                _ => panic!("unexpected operation"),
            })
        });
        assert_eq!(
            reads,
            if failure == Some(Kind::GenerationMismatch) {
                2
            } else {
                1
            }
        );
        let expected = if deleted {
            CredentialObservation::Unavailable
        } else if failure == Some(Kind::Io) {
            assert_eq!(stored, legacy_key());
            CredentialObservation::Io
        } else {
            CredentialObservation::Contents(blake3::hash(&stored))
        };
        assert_eq!(observations[&provider], expected);
        assert_eq!(
            profiles.providers.contains_key(&provider),
            matches!(expected, CredentialObservation::Contents(_))
        );
        assert!(!format!("{observations:?}").contains("canary"));
    }
}

#[test]
fn credential_deleted_before_conversion_cas_requires_login() {
    let provider = ProviderName::new("chatgpt");
    let original = br#"{"version":0,"kind":"chatgpt_oauth","access_token":"a","refresh_token":"r","expires_at_ms":1}"#;
    for deleted in [true, false] {
        let mut profiles = try_load_settings_profiles(vec![(
        provider.clone(),
        br#"{"kind":"chatgpt","credential":{"kind":"oauth","identity":"0123456789abcdef0123456789abcdef"}}"#.to_vec(),
    )]).expect("settings");
        let mut replacement = None;
        let observations = hydrate_profile_credentials_with(&mut profiles, |reference| {
            read_for_hydration(reference, |op| match op {
                Op::ReadFile { .. } => match replacement.take() {
                    None => Ok(Value::ReadFile {
                        contents: original.to_vec(),
                    }),
                    Some(_) if deleted => Err(rpc_error(Kind::NotFound)),
                    Some(contents) => Ok(Value::ReadFile { contents }),
                },
                Op::CompareAndSwapFile { contents, .. } => {
                    replacement = Some(contents);
                    Err(rpc_error(Kind::NotFound))
                }
                _ => panic!("unexpected operation"),
            })
        });
        assert_eq!(
            observations[&provider],
            if deleted {
                CredentialObservation::Unavailable
            } else {
                CredentialObservation::Io
            }
        );
        assert_eq!(profiles.missing_login(&provider), deleted);
        assert!(!profiles.providers.contains_key(&provider));
    }
}

#[test]
fn credential_conversion_rejects_invalid_records_without_writing() {
    let reference = ProviderCredentialReference::new(
        ProviderCredentialIdentity::random(),
        ProviderCredentialSlot::ApiKey,
        None,
    )
    .expect("reference");
    let valid = encode(&json!({"version":0,"kind":"api_key","value":"canary"})).expect("key");
    for bytes in [
        b"{canary".to_vec(),
        [legacy_key(),vec![0]].concat(),
        [valid,vec![0]].concat(),
        br#"{"version":1,"kind":"api_key","value":"canary"}"#.to_vec(),
        br#"{"version":0,"kind":"chatgpt_oauth","access_token":"canary","refresh_token":"r","expires_at_ms":1}"#.to_vec(),
        encode(&json!([0,"api_key","canary"])).expect("array"),
        [legacy_key(),vec![b' ';1024*1024]].concat(),
    ] {
        let result = read_for_hydration(&reference, |op| {
            assert!(matches!(op,Op::ReadFile{..}));
            Ok(Value::ReadFile{contents:bytes.clone()})
        }).expect("read");
        let Value::ReadFile{contents} = result else {panic!("read result")};
        let error = decode::<credential_record::ApiKeyCredential>(&contents).err().expect("runtime rejects");
        assert!(!error.to_string().contains("canary"));
    }
}
