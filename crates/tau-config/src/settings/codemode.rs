use serde::{Deserialize, Serialize};

/// Which tool interfaces a role can expose to the model.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Codemode {
    /// Use ordinary tools. Other routes may still reserve the `exec` name.
    #[default]
    Disabled,
    /// Offer the Python sandbox alongside ordinary tools.
    Hybrid,
    /// Offer Python, authorized native harness controls, and configured hosted
    /// tools directly; nest other eligible tools in Python.
    #[serde(rename = "exclusive")]
    ExecOnly,
}

/// Private Configure policy for the built-in provider.
pub const PROVIDER_CODEMODE_KEY: &str = "_tau_codemode";

impl TryFrom<serde_json::Value> for CodemodePolicy {
    type Error = String;

    fn try_from(value: serde_json::Value) -> Result<Self, Self::Error> {
        if value.is_array() {
            let rules: Vec<Rule> = serde_json::from_value(value)
                .map_err(|e| format!("invalid codemode rules: {e}"))?;
            if let Some(i) = rules.iter().position(|rule| rule.model.is_none())
                && i + 1 != rules.len()
            {
                return Err(format!("codemode[{i}] without model must be last"));
            }
            return Ok(Self(rules.into()));
        }
        let mode = match value {
            serde_json::Value::Bool(false) => Codemode::Disabled,
            serde_json::Value::String(s) if s == "hybrid" => Codemode::Hybrid,
            serde_json::Value::Bool(true) => Codemode::ExecOnly,
            _ => return Err("expected codemode to be false, hybrid, true, or a rule list".into()),
        };
        Ok(mode.into())
    }
}

/// A startup policy shared by all agents and provider profiles.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(try_from = "serde_json::Value")]
pub struct CodemodePolicy(std::sync::Arc<[Rule]>);

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Rule {
    /// Resolved provider/model glob, absent for the final fallback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model: Option<ModelPattern>,
    /// Interface selected by this rule.
    mode: Codemode,
}

/// Keep the authored pattern and its compiled matcher together.
#[derive(Debug, Deserialize)]
#[serde(try_from = "String")]
struct ModelPattern(globset::GlobMatcher);

impl TryFrom<String> for ModelPattern {
    type Error = String;

    fn try_from(pattern: String) -> Result<Self, Self::Error> {
        if pattern.trim().is_empty() {
            return Err("empty model pattern".into());
        }
        globset::Glob::new(&pattern)
            .map(|glob| Self(glob.compile_matcher()))
            .map_err(|error| error.to_string())
    }
}

impl Serialize for ModelPattern {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.0.glob().glob())
    }
}

impl From<Codemode> for CodemodePolicy {
    fn from(mode: Codemode) -> Self {
        Self([Rule { model: None, mode }].into())
    }
}

impl CodemodePolicy {
    /// Select the first matching rule, or only the fallback for a route-less
    /// preview.
    pub fn select(&self, route: Option<(&str, &str)>) -> Codemode {
        let mut qualified = None;
        self.0
            .iter()
            .find(|rule| match &rule.model {
                None => true,
                Some(glob) => route.is_some_and(|(provider, model)| {
                    glob.0.is_match(
                        qualified
                            .get_or_insert_with(|| format!("{provider}/{model}"))
                            .as_str(),
                    )
                }),
            })
            .map_or(Codemode::Disabled, |rule| rule.mode)
    }

    /// Reserve the built-in name if any route may need Python.
    pub fn reserves_exec(&self) -> bool {
        self.0.iter().any(|rule| rule.mode != Codemode::Disabled)
    }

    pub(super) fn profile_config(&self) -> serde_json::Value {
        serde_json::json!(&*self.0)
    }

    /// Project uniform policies to the legacy Lite flag. Hybrid and Disabled
    /// both select Standard; this projection is not a settings round trip.
    pub fn provider_config(&self) -> serde_json::Value {
        match self.0.as_ref() {
            [
                Rule {
                    model: None, mode, ..
                },
            ] => (*mode == Codemode::ExecOnly).into(),
            rules => serde_json::json!(rules),
        }
    }
}
