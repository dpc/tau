use serde::Deserialize;

use super::{ExtensionFilesystemIsolation, TauStateAccess};

/// Global isolation and launcher policy for supervised extensions.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct ExtensionLaunchPolicy {
    /// Owner of the filesystem isolation policy for all supervised launches.
    #[serde(rename = "extension_filesystem_isolation")]
    pub filesystem_isolation: ExtensionFilesystemIsolation,
    /// Global outer argv prefix for supervised extensions in external mode.
    #[serde(rename = "extension_outer_prefix")]
    pub outer_prefix: Vec<String>,
    /// Default Tau-state presentation for supervised extension instances.
    pub tau_state_access: TauStateAccess,
}

impl ExtensionLaunchPolicy {
    /// Reject launch settings that cannot honor the selected isolation mode.
    pub(super) fn validate(&self) -> Result<(), &'static str> {
        let Some(program) = self.outer_prefix.first() else {
            return Ok(());
        };
        if self.filesystem_isolation != ExtensionFilesystemIsolation::External {
            return Err(
                "nonempty `extension_outer_prefix` requires `extension_filesystem_isolation: external`",
            );
        }
        if program.is_empty() || self.outer_prefix.iter().any(|arg| arg.contains('\0')) {
            return Err(
                "`extension_outer_prefix` requires a nonempty executable and NUL-free arguments",
            );
        }
        Ok(())
    }
}
