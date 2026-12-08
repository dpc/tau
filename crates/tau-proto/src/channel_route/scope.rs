use serde::{Deserialize, Serialize};

use crate::{ConnectionId, ExtensionName};

/// Whether a native identity may survive loss of the authenticating bridge.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RouteLifetime {
    /// Revalidate the same authenticated installation and native resource.
    Stable,
    /// Expires on bridge disconnect or native incarnation change.
    Live {
        /// Token unique to this native root **and generation** in the bridge
        /// connection and installation. Only descendants of that lifetime root
        /// share it. Distinct roots and reopened roots must use distinct
        /// tokens; a per-root generation counter alone is insufficient.
        incarnation: String,
    },
}

/// Authenticated native identity, independent of human-readable selectors.
///
/// Installation components form one exact tuple, not a matchable path. Each
/// lineage element identifies one assignable resource inside its parent. Use
/// typed or namespaced native IDs where the provider reuses IDs across kinds.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(try_from = "ScopeFields")]
pub struct NativeScope {
    /// Adapter-verified account/tenant/bot identity, not a configured alias.
    installation: Vec<String>,
    /// Canonical opaque resource IDs, broadest to most specific.
    lineage: Vec<String>,
    /// Persistence constraint on this native resource identity.
    lifetime: RouteLifetime,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScopeFields {
    installation: Vec<String>,
    lineage: Vec<String>,
    lifetime: RouteLifetime,
}
impl TryFrom<ScopeFields> for NativeScope {
    type Error = &'static str;
    fn try_from(f: ScopeFields) -> Result<Self, Self::Error> {
        Self::new(f.installation, f.lineage, f.lifetime)
    }
}
impl NativeScope {
    /// Validate a native identity before advertising or recording it. An empty
    /// topic is valid within a channel; there is no assignable instance root.
    pub fn new(
        installation: Vec<String>,
        lineage: Vec<String>,
        lifetime: RouteLifetime,
    ) -> Result<Self, &'static str> {
        let valid = |s: &str| s.len() <= 1024 && !s.chars().any(char::is_control);
        if installation.is_empty()
            || installation.len() > 8
            || installation.iter().any(|s| s.is_empty() || !valid(s))
        {
            return Err("invalid installation identity");
        }
        if lineage.is_empty()
            || lineage.len() > 16
            || lineage
                .iter()
                .enumerate()
                .any(|(i, s)| !valid(s) || (s.is_empty() && (i == 0 || i + 1 != lineage.len())))
        {
            return Err("invalid route lineage");
        }
        if let RouteLifetime::Live { incarnation } = &lifetime
            && (incarnation.is_empty() || !valid(incarnation))
        {
            return Err("invalid route incarnation");
        }
        Ok(Self {
            installation,
            lineage,
            lifetime,
        })
    }

    /// Compare two native lineages *within the same authenticated bridge*. The
    /// caller must establish configured instance and, for live resources,
    /// connection equality.
    pub fn covers_in_same_bridge(&self, other: &Self) -> bool {
        self.installation == other.installation
            && self.lifetime == other.lifetime
            && other.lineage.starts_with(&self.lineage)
    }

    /// Number of whole resources in the lineage, for most-specific selection.
    pub fn depth(&self) -> usize {
        self.lineage.len()
    }

    /// Expose native keys to the owning adapter, with component boundaries
    /// intact.
    pub fn lineage(&self) -> &[String] {
        &self.lineage
    }

    /// Borrow the exact installation tuple this resource belongs to.
    pub fn installation(&self) -> &[String] {
        &self.installation
    }

    /// Inspect the bridge's stability claim before storing an assignment.
    pub fn lifetime(&self) -> &RouteLifetime {
        &self.lifetime
    }
}

/// Harness-side match key. Bind only with authenticated connection metadata,
/// never the instance prefix or connection identifier supplied in a selector.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ScopedResource {
    /// Actual configured bridge name supplied by the harness.
    instance: ExtensionName,
    /// Live resources additionally belong to the authenticated connection.
    connection: Option<ConnectionId>,
    /// Verified native key supplied by that bridge.
    native: NativeScope,
}
impl ScopedResource {
    /// Bind an adapter resource to the host's authenticated bridge identity.
    pub fn bind(instance: ExtensionName, connection: &ConnectionId, native: NativeScope) -> Self {
        let connection =
            matches!(native.lifetime, RouteLifetime::Live { .. }).then(|| connection.clone());
        Self {
            instance,
            connection,
            native,
        }
    }

    /// Match equality or an explicit whole native ancestor on the same lane.
    pub fn covers(&self, resource: &Self) -> bool {
        self.instance == resource.instance
            && self.connection == resource.connection
            && self.native.covers_in_same_bridge(&resource.native)
    }

    /// Borrow the authenticated native scope and its specificity.
    pub fn native(&self) -> &NativeScope {
        &self.native
    }
}
