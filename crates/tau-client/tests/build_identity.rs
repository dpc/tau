enum CallerValue {
    None,
}

/// The macro resolves Option variants even when the caller imports its own.
#[test]
fn package_build_identity_with_shadowed_none() {
    use CallerValue::None;

    let _ = None;
    let identity = tau_client::package_build_identity!();
    assert_eq!(identity.release, env!("CARGO_PKG_VERSION"));
}
