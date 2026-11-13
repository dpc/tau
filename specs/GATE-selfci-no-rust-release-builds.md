# GATE-selfci-no-rust-release-builds: No Rust release builds in SelfCI

## Gate

SelfCI must never build any part of this repository's Rust code in a release
profile. This includes transitive builds, optional full checks, and direct Cargo
invocations. Neither temporary nor permanent release-build lanes are
acceptable.

## Justification

SelfCI must remain a non-release validation loop; release compilation does not
belong in routine development checks. Release packaging belongs outside SelfCI;
see [release builds](../docs/release-builds.md).
