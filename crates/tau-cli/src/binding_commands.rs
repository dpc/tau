//! Command-mode entry points for direct terminal binding actions.

use tau_cli_term::{CommandName, CompletionData, CompletionItem};

/// The reserved built-in command root for direct binding actions.
pub(crate) const ROOT: &str = ":action";

const ACTIONS: &[(&str, &str)] = &[
    ("agent-pick", "Pick a currently active agent with fzf"),
    ("agent-pick-all", "Pick any current live agent with fzf"),
    (
        "verbose-mode-toggle",
        "Toggle compact conversation and verbose diagnostic display",
    ),
];

/// Offers the commandable binding IDs using the standard argument matcher.
pub(crate) fn register_completion(data: &CompletionData) {
    data.set_arg_completions(
        CommandName::new(ROOT),
        ACTIONS
            .iter()
            .map(|&(name, help)| CompletionItem::new(name, help))
            .collect(),
    );
}

/// Recognizes the namespace and validates one binding ID with no extra
/// arguments.
pub(crate) fn parse(text: &str) -> Option<Result<&'static str, &'static str>> {
    let mut words = text.split_whitespace();
    if words.next()? != ROOT {
        return None;
    }
    let action = words.next();
    Some(match (action, words.next()) {
        (Some(id), None) => ACTIONS
            .iter()
            .find_map(|&(name, _)| (name == id).then_some(name))
            .ok_or("unknown binding action; type `:action ` for available actions"),
        _ => Err("usage: :action <binding-action>; type `:action ` for available actions"),
    })
}
