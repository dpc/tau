use tau_config::settings as path_tau_config_settings;

use super::*;

/// The interactive fallback names a role in the built-in settings.
#[test]
fn fallback_role_exists_in_built_in_settings() {
    let built_in = path_tau_config_settings::HarnessSettings::built_in();
    assert!(built_in.roles.contains_key(DEFAULT_AGENT_ROLE));
}
