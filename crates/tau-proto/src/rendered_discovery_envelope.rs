//! Rendering metadata derived from typed discovery, never from payload tags.

/// One canonical discovery envelope with its source identity still attached.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RenderedDiscoveryEnvelope {
    /// Authority already resolved by the discovery loader.
    pub authority: crate::ContextAuthority,
    /// Discovery kind and source path, independent of the rendered text.
    pub source: DiscoveryEnvelopeSource,
    /// Exact model-facing envelope bytes, including shared escaping.
    pub text: String,
}

/// Source information useful when presenting a rendered discovery envelope.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DiscoveryEnvelopeSource {
    /// Current per-agent state reported by one configured shell.
    ShellWorkdir,
    /// Skill advertisements grouped by authority.
    Skills,
    /// Scoped user instructions identified by their target in model context.
    ScopedAgentsMd {
        /// Directory where the instructions apply.
        directory: String,
    },
    /// Instructions from one canonical AGENTS.md source.
    AgentsMd {
        /// Canonical source path from the typed discovery identity.
        path: String,
    },
}
