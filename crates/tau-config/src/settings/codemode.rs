use serde::{Deserialize, Serialize};

/// Which tool interfaces a role can expose to the model.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Codemode {
    /// Use ordinary tools. Other routes may still reserve the `exec` name.
    #[default]
    Disabled,
    /// Offer the sandbox alongside ordinary tools.
    Hybrid,
    /// Offer exec, authorized native harness controls, and configured hosted
    /// tools directly; nest other eligible tools in exec.
    #[serde(rename = "exclusive")]
    ExecOnly,
}

/// Language of a named sandbox, independent of tool exposure.
#[derive(
    Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum Interpreter {
    /// Restricted Python via Monty.
    #[default]
    Python,
    /// Experimental Tau Scheme subset.
    Scheme,
}

/// Effective policy for one resolved prompt model.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CodemodeSelection {
    /// Direct vs nested tool exposure.
    pub mode: Codemode,
    /// Language of both the prompt and the executing worker.
    pub interpreter: Interpreter,
    /// Allow Scheme result reads to consume tool handles automatically.
    pub implicit_wait: bool,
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
            if let Some(i) = rules
                .iter()
                .position(|rule| rule.implicit_wait && rule.interpreter != Interpreter::Scheme)
            {
                return Err(format!(
                    "codemode[{i}].implicit_wait requires interpreter: scheme"
                ));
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
    /// Omitted rules keep the original Python behavior.
    #[serde(default)]
    interpreter: Interpreter,
    /// Scheme-only experiment; explicit waits remain the default.
    #[serde(default)]
    implicit_wait: bool,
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
        Self(
            [Rule {
                model: None,
                mode,
                interpreter: Interpreter::Python,
                implicit_wait: false,
            }]
            .into(),
        )
    }
}

impl CodemodePolicy {
    /// Select the first matching rule, or only the fallback for a route-less
    /// preview.
    pub fn select(&self, route: Option<(&str, &str)>) -> Codemode {
        self.resolve(route).mode
    }

    /// Freeze both parts from the same first matching rule.
    pub fn resolve(&self, route: Option<(&str, &str)>) -> CodemodeSelection {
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
            .map(|rule| CodemodeSelection {
                mode: rule.mode,
                interpreter: rule.interpreter,
                implicit_wait: rule.implicit_wait,
            })
            .unwrap_or_default()
    }

    /// Reserve the built-in name if any route may need a sandbox.
    pub fn reserves_exec(&self) -> bool {
        self.0.iter().any(|rule| rule.mode != Codemode::Disabled)
    }

    /// Whether any enabled rule can select this worker.
    pub fn uses_interpreter(&self, interpreter: Interpreter) -> bool {
        self.0
            .iter()
            .any(|rule| rule.mode != Codemode::Disabled && rule.interpreter == interpreter)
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
            rules => serde_json::Value::Array(
                rules
                    .iter()
                    .map(|rule| {
                        let mut projection = serde_json::json!({"mode":rule.mode});
                        if let Some(model) = &rule.model {
                            projection["model"] = serde_json::json!(model);
                        }
                        projection
                    })
                    .collect(),
            ),
        }
    }
}
