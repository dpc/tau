# GATE-selfci-no-rust-release-builds: No Tau product Rust release builds in SelfCI

## Gate

SelfCI must validate Tau product Rust code in non-release profiles. This applies
to transitive builds, optional full checks, and direct Cargo invocations.
Standalone development utilities supplied by the dev shell are tooling, not
product builds.

## Justification

SelfCI must remain a non-release validation loop for Tau product code. Product
release compilation does not belong in routine development checks. Tau product
release packaging belongs outside SelfCI; see
[release builds](../docs/release-builds.md).
