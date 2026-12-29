mod support;

use std::collections::BTreeSet;

/// Guards the production `tau` wrapper's component registry against drifting
/// away from the harness built-in extension suffixes that launch
/// `tau component <name>` children. A missing registration would make the
/// corresponding built-in unusable even though the harness configuration still
/// resolves it successfully.
#[test]
fn bundled_extension_components_are_discoverable() {
    let root = tempfile::tempdir().expect("create isolated Tau root");
    let output = support::isolated_tau_command(env!("CARGO_BIN_EXE_tau"), root.path())
        .arg("component")
        .arg("__missing_component_for_discovery_test__")
        .output()
        .expect("run tau component");

    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).expect("stderr is utf8");
    assert!(stderr.contains("unknown component"));

    for component in expected_builtin_component_names() {
        assert!(
            stderr.contains(&component),
            "unknown-component diagnostics should list bundled component {component}; stderr:\n{stderr}"
        );
    }
}

fn expected_builtin_component_names() -> BTreeSet<String> {
    tau_harness::builtin_extensions()
        .into_iter()
        .filter_map(|extension| match extension.suffix.as_slice() {
            [component, name] if component == "component" => Some(name.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn code_mode_requires_an_exact_private_invocation() {
    for selector in [
        tau_harness::PYTHON_WORKER_ARG,
        tau_harness::SCHEME_WORKER_ARG,
    ] {
        let root = tempfile::tempdir().expect("private root");
        let mut command = support::isolated_tau_command(env!("CARGO_BIN_EXE_tau"), root.path());
        command.arg(selector);
        let output = command.output().expect("worker at EOF");
        assert!(output.stdout.is_empty());
        #[cfg(feature = "codemode")]
        assert!(output.status.success(), "{output:?}");
        #[cfg(not(feature = "codemode"))]
        {
            assert!(!output.status.success());
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("without the codemode feature")
            );
        }
        let extra = command.arg("unexpected").output().expect("extra argument");
        assert!(!extra.status.success(), "{extra:?}");
        assert!(!String::from_utf8_lossy(&extra.stderr).contains("without the codemode feature"));
    }
}
