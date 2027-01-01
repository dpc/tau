//! Converts finite backend failure classes to protocol evidence.

use super::RetryClass;

/// Maps internal failure classes to their stable protocol categories.
pub(super) fn retry_class_provider_category(class: RetryClass) -> tau_proto::ProviderRetryCategory {
    match class {
        RetryClass::Transport => tau_proto::ProviderRetryCategory::Transport,
        RetryClass::Overload => tau_proto::ProviderRetryCategory::Overload,
        RetryClass::Throttle => tau_proto::ProviderRetryCategory::Throttle,
        RetryClass::UsageWindow => tau_proto::ProviderRetryCategory::UsageWindow,
        RetryClass::Account => tau_proto::ProviderRetryCategory::Account,
        RetryClass::Auth => tau_proto::ProviderRetryCategory::Auth,
        RetryClass::IncompleteThinking | RetryClass::Unknown => {
            tau_proto::ProviderRetryCategory::Unknown
        }
    }
}

/// Keep a fixed diagnosis when semantic progress rules out a retry report.
pub(super) fn describe_summary_failure(
    terminal: &mut tau_proto::ProviderResponseFinishedReport,
    class: RetryClass,
) {
    if class == RetryClass::IncompleteThinking {
        terminal.error_category = Some(tau_proto::ProviderErrorCategory::IncompleteThinking);
        terminal.error = Some(class.public_reason().to_owned());
    }
}
