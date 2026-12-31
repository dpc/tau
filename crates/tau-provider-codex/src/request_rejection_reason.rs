//! Closed public labels for recognized Codex request rejections.

use crate::moderation::ModerationBlock;

/// An explicit provider rejection whose fixed label is safe to show to users.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RequestRejectionReason {
    /// The provider rejected the request under its cyber policy.
    CyberPolicy,
    /// The provider rejected the request under its biological safety policy.
    BioPolicy,
    /// The provider rejected the request under its misalignment policy.
    MisalignmentPolicy,
    /// The provider rejected the prompt as invalid.
    InvalidPrompt,
    /// The provider rejected the prompt as invalid and said it was flagged.
    InvalidPromptFlagged,
    /// The requested model does not exist or is unavailable to this account.
    ModelNotFound,
    /// The provider explicitly blocked the request without naming a policy.
    RequestBlocked,
    /// The provider blocked the request and named an allowlisted detector.
    RequestBlockedBy(ModerationBlock),
}

impl RequestRejectionReason {
    /// Recognize only the exact codes already treated as terminal rejections.
    pub(crate) fn from_code(code: Option<&str>) -> Option<Self> {
        match code {
            Some("cyber_policy") => Some(Self::CyberPolicy),
            Some("bio_policy") => Some(Self::BioPolicy),
            Some("misalignment_policy_violation") => Some(Self::MisalignmentPolicy),
            Some("invalid_prompt") => Some(Self::InvalidPrompt),
            Some("model_not_found") => Some(Self::ModelNotFound),
            _ => None,
        }
    }

    /// Refine an invalid-prompt rejection for display without changing its
    /// code.
    pub(crate) fn with_display_message(self, message: &str) -> Self {
        const POLICY_NOTICE: &str =
            "Invalid prompt: your prompt was flagged as potentially violating our usage policy.";
        if self == Self::InvalidPrompt && message.starts_with(POLICY_NOTICE) {
            Self::InvalidPromptFlagged
        } else {
            self
        }
    }

    /// Refine only an already classified request block for display.
    pub(crate) fn with_moderation(self, block: Option<ModerationBlock>) -> Self {
        match (self, block) {
            (Self::RequestBlocked, Some(block)) => Self::RequestBlockedBy(block),
            _ => self,
        }
    }

    /// Return a display-only category without retaining provider prose.
    pub(crate) const fn error_category(self) -> tau_proto::ProviderErrorCategory {
        use tau_proto::ProviderErrorCategory as Category;
        match self {
            Self::InvalidPromptFlagged => Category::PromptFlagged,
            Self::InvalidPrompt => Category::InvalidPrompt,
            _ => Category::RequestRejected,
        }
    }

    /// Return a fixed local label without exposing provider-authored text.
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::CyberPolicy => "cyber_policy",
            Self::BioPolicy => "bio_policy",
            Self::MisalignmentPolicy => "misalignment_policy_violation",
            Self::InvalidPrompt | Self::InvalidPromptFlagged => "invalid_prompt",
            Self::ModelNotFound => "model_not_found",
            Self::RequestBlocked => "request_blocked",
            Self::RequestBlockedBy(block) => block.label(),
        }
    }
}
