//! Command-mode and argument completion content + menu rendering.
//!
//! State and lifecycle live in [`tau_cli_term_raw`]; this module
//! supplies the *content* (which candidates exist for a given buffer)
//! and the *presentation* (how the menu block is laid out and styled).
//!
//! Public types:
//! - [`CommandCompletion`] — command completion entry
//! - [`CompletionItem`] / [`CompletionData`] — dynamic argument completions
//! - [`build_candidates`] — turns the current buffer into a `Vec<Candidate>`
//! - [`render_menu_block`] — turns a [`CompletionView`] into a [`StyledBlock`]

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::{collections as path_std_collections, fmt};

use tau_cli_term_raw::{Candidate, CompletionView, Span, StyledBlock, StyledText};
use tau_term_screen::{display_width, truncate_middle_to_width, truncate_to_width};
use tau_themes::Theme;

use crate::completion_token::{CompletionToken as PathToken, completion_token as word_token};
use crate::resolve;

mod emoji;

/// Nonblocking application callback for extension-backed completion. `None`
/// requests bang-instance completion; `Some(fuzzy)` requests path completion.
/// The draft stays in the UI; implementations transmit only the decoded token.
pub type RemoteCompleter = Arc<dyn Fn(&str, usize, Option<bool>) -> Vec<Candidate> + Send + Sync>;

/// A command-mode path, including its leading `:` (for example, `":blob
/// edit"`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CommandName(String);

impl CommandName {
    /// Creates a canonical command path.
    ///
    /// # Panics
    ///
    /// Panics unless `name` starts with `:` and has one or more tokens
    /// separated by single spaces. Tokens start with an ASCII alphanumeric
    /// character and contain only ASCII alphanumeric, `_`, or `-` characters.
    pub fn new(name: impl Into<String>) -> Self {
        let s = name.into();
        assert!(
            is_valid_command_name(&s),
            "CommandName must be ':' followed by a canonical command path"
        );
        Self(s)
    }

    /// Returns the command name as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for CommandName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// One command-mode completion entry with its display description.
#[derive(Clone, Debug)]
pub struct CommandCompletion {
    /// Command path typed by the user, including the leading `:`.
    pub name: CommandName,
    /// Human-readable description shown in the completion menu.
    pub description: String,
}

impl CommandCompletion {
    /// Creates a command-mode entry with a display description for completion
    /// menus.
    ///
    /// # Panics
    ///
    /// Panics when `name` does not satisfy [`CommandName::new`].
    pub fn new(name: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            name: CommandName::new(name),
            description: description.into(),
        }
    }
}

pub(crate) fn is_valid_command_name(name: &str) -> bool {
    let Some(path) = name.strip_prefix(':') else {
        return false;
    };
    path.split(' ').all(|token| {
        let mut chars = token.chars();
        chars.next().is_some_and(|ch| ch.is_ascii_alphanumeric())
            && chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-'))
    })
}

/// Matches a complete canonical command path at the start of input and returns
/// the untouched suffix, including any whitespace separating arguments.
pub fn strip_command_path<'a>(text: &'a str, path: &str) -> Option<&'a str> {
    let mut rest = text;
    for word in path.split(' ') {
        rest = rest.trim_start();
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        if &rest[..end] != word {
            return None;
        }
        rest = &rest[end..];
    }
    Some(rest)
}

/// A single argument completion candidate.
#[derive(Clone, Debug)]
pub struct CompletionItem {
    /// Optional display-only abbreviation; insertion always uses `value`.
    pub label: Option<String>,
    /// Preserve both ends of the display label in narrow menus.
    middle_fit_label: bool,
    /// Text inserted into the prompt when this completion is accepted.
    pub value: String,
    /// Human-readable description shown beside the value in the menu.
    pub description: String,
}

impl CompletionItem {
    /// Creates an argument completion with a menu description.
    pub fn new(value: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            label: None,
            middle_fit_label: false,
            value: value.into(),
            description: description.into(),
        }
    }

    /// Creates an argument completion with no menu description.
    pub fn plain(value: impl Into<String>) -> Self {
        Self {
            label: None,
            middle_fit_label: false,
            value: value.into(),
            description: String::new(),
        }
    }

    /// Fits the label from both ends without changing the insertion value.
    pub fn with_middle_fit_label(mut self) -> Self {
        self.middle_fit_label = true;
        self
    }

    /// Sets a display label without changing the exact inserted value.
    pub fn with_label(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }

    /// Transfers presentation fields before buffer-local replacement is set.
    fn into_candidate(self) -> Candidate {
        Candidate {
            label: self.label.unwrap_or(self.value),
            description: self.description,
            replacement: String::new(),
            cursor: 0,
            middle_fit_label: self.middle_fit_label,
            acceptance: None,
        }
    }
}

/// Closure that produces argument completions for a command,
/// given the already-typed args (the last element is the partial arg
/// being completed; may be empty for "just typed a space").
///
/// The closure is responsible for filtering and ranking — callers do
/// no further processing. For the common flat-list case use
/// [`CompletionData::set_arg_completions`], which builds an appropriate
/// closure internally.
pub type ArgCompleter = Arc<dyn Fn(&[&str]) -> Vec<CompletionItem> + Send + Sync>;

/// Mutable completion state shared with background renderer updates.
#[derive(Default)]
struct CompletionInner {
    /// Application-owned cache lookup; never local filesystem enumeration.
    remote_completer: Option<RemoteCompleter>,
    /// Description replacements for intrinsic command-root candidates.
    static_command_descriptions: HashMap<CommandName, String>,
    arg_completers: HashMap<CommandName, ArgCompleter>,
    dynamic_arg_completers: HashMap<CommandName, ArgCompleter>,
    dynamic_commands: Vec<CommandCompletion>,
    agent_mention_completer: Option<ArgCompleter>,
    session_completer: Option<ArgCompleter>,
}

/// Thread-safe storage for dynamic command and argument completions.
///
/// Clone this handle and pass it to background threads that need to
/// update available completions (e.g. when the harness sends a model
/// list or an extension publishes an action schema).
#[derive(Clone, Default)]
pub struct CompletionData {
    inner: Arc<Mutex<CompletionInner>>,
}

impl CompletionData {
    /// Install a nonblocking remote-completion cache lookup.
    pub fn set_remote_completer(&self, completer: RemoteCompleter) {
        self.inner
            .lock()
            .expect("completion data lock")
            .remote_completer = Some(completer);
    }

    /// Invoke outside the storage lock so cache refreshes can update the UI.
    fn remote_candidates(
        &self,
        buffer: &str,
        cursor: usize,
        fuzzy: Option<bool>,
    ) -> Vec<Candidate> {
        let completer = self
            .inner
            .lock()
            .expect("completion data lock")
            .remote_completer
            .clone();
        completer.map_or_else(Vec::new, |complete| complete(buffer, cursor, fuzzy))
    }

    /// Creates empty, shareable dynamic completion storage.
    pub fn new() -> Self {
        Self::default()
    }

    /// Replaces extension-provided root commands shown alongside the
    /// static command registry.
    pub fn set_dynamic_commands(&self, commands: Vec<CommandCompletion>) {
        self.set_dynamic_commands_and_arg_completers(commands, Vec::new());
    }

    /// Replaces extension-provided root commands and their nested
    /// argument/subcommand completers as one atomic snapshot.
    pub fn set_dynamic_commands_and_arg_completers(
        &self,
        commands: Vec<CommandCompletion>,
        arg_completers: Vec<(CommandName, ArgCompleter)>,
    ) {
        let mut inner = self.inner.lock().expect("completion data lock");
        inner.dynamic_commands = commands;
        inner.dynamic_arg_completers = arg_completers.into_iter().collect();
    }

    /// Replaces descriptions for existing intrinsic command-root candidates.
    ///
    /// This changes display text only: it cannot add a command or alter its
    /// insertion text.
    pub fn set_static_command_descriptions(
        &self,
        descriptions: impl IntoIterator<Item = (CommandName, String)>,
    ) {
        self.inner
            .lock()
            .expect("completion data lock")
            .static_command_descriptions = descriptions.into_iter().collect();
    }

    /// Sets a flat, single-arg completion list for a command.
    /// Items are ranked prefix-match-first, substring-match-second
    /// (case-insensitive). For commands that take more than one arg
    /// or need to react to prior args, use
    /// [`CompletionData::set_arg_completer`].
    pub fn set_arg_completions(&self, command: CommandName, items: Vec<CompletionItem>) {
        // Precompute lowercased haystacks once at insertion time so
        // the per-keystroke match loop doesn't reallocate.
        let indexed: Arc<Vec<(CompletionItem, String)>> = Arc::new(
            items
                .into_iter()
                .map(|item| {
                    let lower = item.value.to_lowercase();
                    (item, lower)
                })
                .collect(),
        );
        let completer: ArgCompleter = Arc::new(move |args: &[&str]| {
            // Single-arg completion only — multi-arg buffers fall
            // through to no candidates.
            if args.len() != 1 {
                return Vec::new();
            }
            let needle = args[0].to_lowercase();
            let mut prefix_matches = Vec::new();
            let mut substr_matches = Vec::new();
            for (item, value_lower) in indexed.iter() {
                if needle.is_empty() || value_lower.starts_with(&needle) {
                    prefix_matches.push(item.clone());
                } else if value_lower.contains(&needle) {
                    substr_matches.push(item.clone());
                }
            }
            prefix_matches.extend(substr_matches);
            prefix_matches
        });
        self.inner
            .lock()
            .expect("completion data lock")
            .arg_completers
            .insert(command, completer);
    }

    /// Registers a custom argument completer for a command.
    /// The closure receives the args typed so far (with the partial
    /// last element being completed) and returns ranked candidates.
    pub fn set_arg_completer(&self, command: CommandName, completer: ArgCompleter) {
        self.inner
            .lock()
            .expect("completion data lock")
            .arg_completers
            .insert(command, completer);
    }

    fn match_arg_completer<'a>(
        &self,
        text: &'a str,
        builtin: Option<(&CommandName, &'a str)>,
    ) -> Option<(&'a str, ArgCompleter)> {
        let inner = self.inner.lock().expect("completion data lock");
        if let Some((name, rest)) = builtin {
            return Some((rest, inner.arg_completers.get(name)?.clone()));
        }
        inner
            .arg_completers
            .iter()
            .chain(&inner.dynamic_arg_completers)
            .filter_map(|(name, completer)| {
                let rest = strip_command_path(text, name.as_str())?;
                (!rest.is_empty()).then_some((rest, completer))
            })
            .min_by_key(|(rest, _)| rest.len())
            .map(|(rest, completer)| (rest, completer.clone()))
    }

    /// Registers prompt-text completion for active agent mentions typed as
    /// `@<partial-agent-id>`.
    pub fn set_agent_mention_completer(&self, completer: ArgCompleter) {
        self.inner
            .lock()
            .expect("completion data lock")
            .agent_mention_completer = Some(completer);
    }

    /// Registers prompt-text completion for running sessions typed as
    /// `&<partial-session-id>`.
    pub fn set_session_completer(&self, completer: ArgCompleter) {
        self.inner
            .lock()
            .expect("completion data lock")
            .session_completer = Some(completer);
    }

    fn get_agent_mention_completer(&self) -> Option<ArgCompleter> {
        self.inner
            .lock()
            .expect("completion data lock")
            .agent_mention_completer
            .clone()
    }

    fn get_session_completer(&self) -> Option<ArgCompleter> {
        self.inner
            .lock()
            .expect("completion data lock")
            .session_completer
            .clone()
    }

    fn root_commands(&self) -> (HashMap<CommandName, String>, Vec<CommandCompletion>) {
        let inner = self.inner.lock().expect("completion data lock");
        (
            inner.static_command_descriptions.clone(),
            inner.dynamic_commands.clone(),
        )
    }

    fn dynamic_commands(&self) -> Vec<CommandCompletion> {
        self.inner
            .lock()
            .expect("completion data lock")
            .dynamic_commands
            .clone()
    }
}

/// Named completion behavior selected by prompt completion config.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompletionRuleKind {
    /// Complete active agent mentions from harness-provided agent data.
    Agents,
    /// Complete running session identifiers from application-provided data.
    Sessions,
    /// Complete filesystem paths by reading the matching directory.
    Path,
    /// Complete filesystem paths, preferring fuzzy git-tracked file matches for
    /// `./<partial>` inside a repository.
    PathFuzzy,
    /// Complete action/command names.
    Actions,
    /// Run an external command when the trigger token is typed exactly.
    Command(Vec<String>),
}

/// A single prompt completion rule keyed by the word prefix that activates it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompletionRule {
    /// Word prefix that activates this completion rule.
    pub prefix: String,
    /// Completion behavior selected for the prefix.
    pub kind: CompletionRuleKind,
}

/// Private nonempty argv retained for one configured completion command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct CompletionCommand {
    /// Executable name passed as argv element zero.
    program: String,
    /// Remaining argv elements passed to the executable unchanged and in order.
    args: Vec<String>,
}

impl CompletionCommand {
    /// Converts a public command argv into its private nonempty runtime form.
    fn from_argv(argv: Vec<String>) -> Option<Self> {
        let mut argv = argv.into_iter();
        Some(Self {
            program: argv.next()?,
            args: argv.collect(),
        })
    }

    /// Returns the executable name selected by the public command argv.
    pub(super) fn program(&self) -> &str {
        &self.program
    }

    /// Returns the executable arguments after the program name.
    pub(super) fn args(&self) -> &[String] {
        &self.args
    }
}

/// Exact command-completion match selected from the private runtime rules.
pub(super) enum CommandCompletionMatch<'a> {
    /// A public command argv with a program, ready for execution.
    Command(&'a CompletionCommand),
    /// A publicly constructed empty command argv, retained for the established
    /// runtime fallback diagnostic.
    EmptyCommand,
}

/// One completion rule retained by the private command-completion runtime.
#[derive(Clone, Debug)]
struct RuntimeCompletionRule {
    /// Word prefix that activates this rule.
    prefix: String,
    /// Runtime behavior selected from the public rule kind.
    kind: RuntimeCompletionRuleKind,
}

impl From<&CompletionRule> for RuntimeCompletionRule {
    fn from(rule: &CompletionRule) -> Self {
        Self {
            prefix: rule.prefix.clone(),
            kind: (&rule.kind).into(),
        }
    }
}

/// Runtime completion behavior with command argv made nonempty before storage.
#[derive(Clone, Debug)]
enum RuntimeCompletionRuleKind {
    /// Complete active agent mentions from harness-provided agent data.
    Agents,
    /// Complete running session identifiers from application-provided data.
    Sessions,
    /// Complete filesystem paths by reading the matching directory.
    Path,
    /// Complete filesystem paths, preferring fuzzy git-tracked file matches.
    PathFuzzy,
    /// Complete action/command names.
    Actions,
    /// Run a configured command, or retain the public empty-argv fallback.
    Command(Option<CompletionCommand>),
}

impl From<&CompletionRuleKind> for RuntimeCompletionRuleKind {
    fn from(kind: &CompletionRuleKind) -> Self {
        match kind {
            CompletionRuleKind::Agents => Self::Agents,
            CompletionRuleKind::Sessions => Self::Sessions,
            CompletionRuleKind::Path => Self::Path,
            CompletionRuleKind::PathFuzzy => Self::PathFuzzy,
            CompletionRuleKind::Actions => Self::Actions,
            CompletionRuleKind::Command(argv) => {
                Self::Command(CompletionCommand::from_argv(argv.clone()))
            }
        }
    }
}

impl CompletionRule {
    /// Parses a `cli.yaml` completion entry such as `complete_path` or
    /// `complete_with_command fzf --filter foo`.
    pub fn parse(prefix: impl Into<String>, spec: &str) -> Option<Self> {
        let prefix = prefix.into();
        let mut parts = spec.split_whitespace();
        let name = parts.next()?;
        let kind = match name {
            "complete_agents" => CompletionRuleKind::Agents,
            "complete_sessions" => CompletionRuleKind::Sessions,
            "complete_path" => CompletionRuleKind::Path,
            "complete_path_fuzzy" => CompletionRuleKind::PathFuzzy,
            "complete_actions" => CompletionRuleKind::Actions,
            "complete_with_command" => {
                let args = parts.map(ToOwned::to_owned).collect::<Vec<_>>();
                if args.is_empty() {
                    return None;
                }
                CompletionRuleKind::Command(args)
            }
            _ => return None,
        };
        Some(Self { prefix, kind })
    }
}

/// Prompt completion rules. If multiple rules match, the longest prefix wins.
#[derive(Clone, Debug)]
pub struct CompletionRules {
    /// Public/config rules retained for the public accessor and completion
    /// menu.
    rules: Vec<CompletionRule>,
    /// Private command runtime derived at the public-rule construction
    /// boundary.
    command_rules: CompletionCommandRules,
}

impl CompletionRules {
    /// Creates rules sorted so the longest matching prefix wins.
    pub fn new(mut rules: Vec<CompletionRule>) -> Self {
        rules.sort_by(|a, b| {
            b.prefix
                .len()
                .cmp(&a.prefix.len())
                .then(a.prefix.cmp(&b.prefix))
        });
        let command_rules = CompletionCommandRules::from_public_rules(&rules);
        Self {
            rules,
            command_rules,
        }
    }

    /// Built-in prompt completion defaults used when no config is supplied.
    pub fn built_in() -> Self {
        Self::new(vec![
            CompletionRule::parse("@", "complete_agents").expect("valid built-in completion"),
            CompletionRule::parse("&", "complete_sessions").expect("valid built-in completion"),
            CompletionRule::parse("./", "complete_path").expect("valid built-in completion"),
            CompletionRule::parse("../", "complete_path").expect("valid built-in completion"),
            CompletionRule::parse("/", "complete_path").expect("valid built-in completion"),
            CompletionRule::parse("~", "complete_path").expect("valid built-in completion"),
            CompletionRule::parse("~/", "complete_path").expect("valid built-in completion"),
        ])
    }

    fn matching_rule(&self, token: &PathToken<'_>) -> Option<&CompletionRule> {
        self.rules.iter().find(|rule| {
            let prefix = match rule.kind {
                CompletionRuleKind::Path | CompletionRuleKind::PathFuzzy => token.decoded.as_str(),
                _ => token.prefix.trim_start_matches(['\'', '"']),
            };
            prefix.starts_with(&rule.prefix)
        })
    }

    /// Returns the argv and replacement surroundings for an exact command
    /// trigger token at the cursor.
    pub fn command_for_exact_token<'a>(
        &'a self,
        buffer: &'a str,
        cursor: usize,
    ) -> Option<(&'a [String], &'a str, &'a str)> {
        let token = exact_command_token(buffer, cursor)?;
        let rule = self.rules.iter().find(|rule| rule.prefix == token.prefix)?;
        match &rule.kind {
            CompletionRuleKind::Command(command) => Some((command, token.before, token.after)),
            _ => None,
        }
    }

    /// Returns the private command runtime derived with these public rules.
    pub(super) fn command_rules(&self) -> &CompletionCommandRules {
        &self.command_rules
    }
}

/// Private command rules converted from the public completion-rule boundary.
#[derive(Clone, Debug)]
pub(super) struct CompletionCommandRules {
    /// All rules in public rule order so duplicate-prefix behavior remains
    /// exact.
    rules: Vec<RuntimeCompletionRule>,
}

impl CompletionCommandRules {
    /// Converts public completion rules at their construction boundary.
    fn from_public_rules(rules: &[CompletionRule]) -> Self {
        Self {
            rules: rules.iter().map(RuntimeCompletionRule::from).collect(),
        }
    }

    /// Returns the private command and replacement surroundings for one exact
    /// command trigger token.
    pub(super) fn command_for_exact_token<'a>(
        &'a self,
        buffer: &'a str,
        cursor: usize,
    ) -> Option<(CommandCompletionMatch<'a>, &'a str, &'a str)> {
        let token = exact_command_token(buffer, cursor)?;
        let rule = self.rules.iter().find(|rule| rule.prefix == token.prefix)?;
        match &rule.kind {
            RuntimeCompletionRuleKind::Command(Some(command)) => Some((
                CommandCompletionMatch::Command(command),
                token.before,
                token.after,
            )),
            RuntimeCompletionRuleKind::Command(None) => Some((
                CommandCompletionMatch::EmptyCommand,
                token.before,
                token.after,
            )),
            _ => None,
        }
    }
}

/// Finds a configured command trigger only when it occupies the complete token
/// at the cursor outside intrinsic command mode.
fn exact_command_token(buffer: &str, cursor: usize) -> Option<PathToken<'_>> {
    if first_non_whitespace_starts_command(buffer) {
        return None;
    }
    let token = word_token(buffer, cursor)?;
    token.suffix.is_empty().then_some(token)
}

impl Default for CompletionRules {
    fn default() -> Self {
        Self::built_in()
    }
}

/// Builds the candidate list for the given buffer/cursor.
pub fn build_candidates(
    commands: &[CommandCompletion],
    data: &CompletionData,
    buffer: &str,
    cursor: usize,
) -> Vec<Candidate> {
    build_candidates_with_rules(commands, data, &CompletionRules::default(), buffer, cursor)
}

/// Builds candidates using explicit prompt completion rules.
pub fn build_candidates_with_rules(
    commands: &[CommandCompletion],
    data: &CompletionData,
    rules: &CompletionRules,
    buffer: &str,
    cursor: usize,
) -> Vec<Candidate> {
    let view = buffer.trim_start();
    let leading_len = buffer.len() - view.len();
    let shell = view.starts_with('!');
    if shell {
        let selector_end = leading_len + view.find(char::is_whitespace).unwrap_or(view.len());
        if (leading_len + 1..=selector_end).contains(&cursor) {
            return data.remote_candidates(buffer, cursor, None);
        }
        if cursor <= leading_len {
            return Vec::new();
        }
    }
    if first_non_whitespace_starts_command(buffer) {
        if cursor < leading_len {
            return Vec::new();
        }
        let view_cursor = clamp_to_char_boundary(view, cursor.saturating_sub(leading_len));
        if view_cursor == 0 {
            return Vec::new();
        }
        return build_command_mode_candidates(commands, data, buffer, leading_len, view_cursor);
    }

    let Some(token) = word_token(buffer, cursor) else {
        return Vec::new();
    };
    let Some(rule) = rules.matching_rule(&token) else {
        return if shell {
            Vec::new()
        } else {
            emoji::candidates(buffer, cursor)
        };
    };

    match &rule.kind {
        CompletionRuleKind::Agents => build_agent_mention_candidates(data, &token, &rule.prefix),
        CompletionRuleKind::Sessions => build_session_candidates(data, &token, &rule.prefix),
        CompletionRuleKind::Path => data.remote_candidates(buffer, cursor, Some(false)),
        CompletionRuleKind::PathFuzzy => data.remote_candidates(buffer, cursor, Some(true)),
        CompletionRuleKind::Actions => {
            build_action_token_candidates(commands, &data.dynamic_commands(), &token, &rule.prefix)
        }
        CompletionRuleKind::Command(_) => Vec::new(),
    }
}

fn build_command_mode_candidates(
    commands: &[CommandCompletion],
    data: &CompletionData,
    buffer: &str,
    leading_len: usize,
    view_cursor: usize,
) -> Vec<Candidate> {
    let view = &buffer[leading_len..];
    let (prior, partial) = view[..view_cursor]
        .rsplit_once(char::is_whitespace)
        .unwrap_or(("", &view[..view_cursor]));
    let (descriptions, dynamic_commands) = data.root_commands();
    let after_cursor = &view[view_cursor..];
    let after_token = after_cursor.trim_start_matches(|ch: char| !ch.is_whitespace());
    let existing_path_suffix = commands
        .iter()
        .chain(&dynamic_commands)
        .filter_map(|cmd| strip_command_path(view, cmd.name.as_str()))
        .filter(|suffix| suffix.len() <= after_token.len())
        .min_by_key(|suffix| suffix.len());
    let mut seen = path_std_collections::HashSet::new();
    let mut candidates = commands
        .iter()
        .chain(&dynamic_commands)
        .filter(|cmd| seen.insert(cmd.name.as_str()))
        .filter_map(|cmd| {
            let name = cmd.name.as_str();
            let suffix = command_completion_suffix(name, prior, partial, after_token)?;
            Some(replace_candidate(
                command_candidate(cmd, descriptions.get(&cmd.name)),
                &buffer[..leading_len],
                name,
                existing_path_suffix.unwrap_or(suffix),
            ))
        })
        .collect::<Vec<_>>();
    // Command names are prefix-filtered. Sort across owners while leaving
    // the argument completers' ranking intact.
    candidates.sort_unstable_by(|a, b| a.label.cmp(&b.label));
    // Built-ins own a complete path even if they take no arguments. Before a
    // path is matched, an extension can still own sibling paths at that root.
    let builtin = match_builtin_path(commands, view);
    candidates.extend(
        build_arg_candidates(data, buffer, leading_len + view_cursor, builtin)
            .into_iter()
            .filter(|candidate| {
                builtin.is_some() || match_builtin_path(commands, &candidate.replacement).is_none()
            }),
    );
    candidates
}

fn match_builtin_path<'a, 'b>(
    commands: &'a [CommandCompletion],
    text: &'b str,
) -> Option<(&'a CommandName, &'b str)> {
    commands
        .iter()
        .filter_map(|cmd| Some((&cmd.name, strip_command_path(text, cmd.name.as_str())?)))
        .min_by_key(|(_, suffix)| suffix.len())
}

// Finish the path while keeping arguments to the right of the cursor.
fn command_completion_suffix<'a>(
    name: &str,
    prior: &str,
    partial: &str,
    mut suffix: &'a str,
) -> Option<&'a str> {
    let mut words = name.split(' ');
    for input in prior.split_whitespace() {
        if words.next()? != input {
            return None;
        }
    }
    if !words.next()?.starts_with(partial) {
        return None;
    }
    for word in words {
        let token = suffix.trim_start();
        let end = token.find(char::is_whitespace).unwrap_or(token.len());
        if end == 0 || !word.starts_with(&token[..end]) {
            break;
        }
        suffix = &token[end..];
    }
    Some(suffix)
}

fn command_candidate(command: &CommandCompletion, description: Option<&String>) -> Candidate {
    Candidate {
        label: command.name.to_string(),
        description: description.unwrap_or(&command.description).clone(),
        replacement: command.name.to_string(),
        cursor: command.name.as_str().len(),
        middle_fit_label: false,
        acceptance: None,
    }
}

fn replace_candidate(candidate: Candidate, before: &str, accepted: &str, after: &str) -> Candidate {
    Candidate {
        replacement: format!("{before}{accepted}{after}"),
        cursor: before.len() + accepted.len(),
        ..candidate
    }
}

fn build_action_token_candidates(
    static_commands: &[CommandCompletion],
    dynamic_commands: &[CommandCompletion],
    token: &PathToken<'_>,
    trigger_prefix: &str,
) -> Vec<Candidate> {
    let partial = token
        .prefix
        .strip_prefix(trigger_prefix)
        .unwrap_or(token.prefix);
    let lookup_prefix = if trigger_prefix == ":" {
        token.prefix.to_owned()
    } else {
        format!(":{partial}")
    };
    let mut seen = path_std_collections::HashSet::new();
    static_commands
        .iter()
        .chain(dynamic_commands)
        .filter(|cmd| {
            let name = cmd.name.as_str();
            !name.contains(' ') && name.starts_with(&lookup_prefix) && seen.insert(name)
        })
        .map(|cmd| command_candidate(cmd, None))
        .map(|candidate| {
            let replacement = if trigger_prefix == ":" {
                candidate.replacement.clone()
            } else {
                format!(
                    "{trigger_prefix}{}",
                    candidate.replacement.trim_start_matches(':')
                )
            };
            replace_candidate(candidate, token.before, &replacement, token.after)
        })
        .collect()
}
fn first_non_whitespace_starts_command(buffer: &str) -> bool {
    let trimmed = buffer.trim_start();
    trimmed.starts_with(':') && !trimmed.starts_with("::")
}

fn build_session_candidates(
    data: &CompletionData,
    token: &PathToken<'_>,
    trigger_prefix: &str,
) -> Vec<Candidate> {
    if token.prefix.contains('/') || token.suffix.contains('/') {
        return Vec::new();
    }
    let Some(completer) = data.get_session_completer() else {
        return Vec::new();
    };
    let partial = token
        .prefix
        .strip_prefix(trigger_prefix)
        .unwrap_or(token.prefix);
    completer(&[partial])
        .into_iter()
        .map(|item| {
            let accepted = format!("{trigger_prefix}{}", item.value);
            replace_candidate(item.into_candidate(), token.before, &accepted, token.after)
        })
        .collect()
}
fn build_agent_mention_candidates(
    data: &CompletionData,
    token: &PathToken<'_>,
    trigger_prefix: &str,
) -> Vec<Candidate> {
    let Some(completer) = data.get_agent_mention_completer() else {
        return Vec::new();
    };
    let partial = token
        .prefix
        .strip_prefix(trigger_prefix)
        .unwrap_or(token.prefix);
    completer(&[partial])
        .into_iter()
        .map(|item| {
            let accepted = format!("{trigger_prefix}{}", item.value);
            replace_candidate(item.into_candidate(), token.before, &accepted, token.after)
        })
        .collect()
}

fn clamp_to_char_boundary(text: &str, cursor: usize) -> usize {
    let mut cursor = cursor.min(text.len());
    while 0 < cursor && !text.is_char_boundary(cursor) {
        cursor -= 1;
    }
    cursor
}

fn build_arg_candidates(
    data: &CompletionData,
    buffer: &str,
    cursor: usize,
    builtin: Option<(&CommandName, &str)>,
) -> Vec<Candidate> {
    let Some((rest, completer)) = data.match_arg_completer(buffer, builtin) else {
        return Vec::new();
    };
    let rest_start = buffer.len() - rest.len();
    if cursor <= rest_start {
        return Vec::new();
    }
    let rest_cursor = cursor - rest_start;
    let token_start = rest[..rest_cursor]
        .char_indices()
        .rev()
        .find_map(|(pos, ch)| ch.is_whitespace().then_some(pos + ch.len_utf8()))
        .unwrap_or(0);
    let token_end = rest[rest_cursor..]
        .find(char::is_whitespace)
        .map(|pos| rest_cursor + pos)
        .unwrap_or(rest.len());

    let mut args: Vec<&str> = rest[..token_start].split_whitespace().collect();
    args.push(&rest[token_start..rest_cursor]);

    // Normalize the separator after the command, keeping any other spacing.
    let separator_len = rest.chars().next().expect("argument separator").len_utf8();
    let replacement_prefix = format!(
        "{} {}",
        &buffer[..rest_start],
        &rest[separator_len..token_start]
    );
    let replacement_suffix = &rest[token_end..];

    completer(&args)
        .into_iter()
        .map(|item| {
            let accepted = item.value.clone();
            replace_candidate(
                item.into_candidate(),
                &replacement_prefix,
                &accepted,
                replacement_suffix,
            )
        })
        .collect()
}

const COMPLETION_MENU_MAX_HEIGHT_PERCENT: usize = 30;

/// Renders the completion menu as a [`StyledBlock`]: each candidate
/// on its own line, with the selected entry highlighted.
pub fn render_menu_block(
    view: &CompletionView,
    theme: &Theme,
    terminal_width: usize,
    terminal_height: usize,
) -> StyledBlock {
    render_menu(view, theme, terminal_width, terminal_height, None)
}

fn completion_menu_max_rows(terminal_height: usize) -> usize {
    (terminal_height * COMPLETION_MENU_MAX_HEIGHT_PERCENT / 100).max(1)
}

fn visible_candidate_range(view: &CompletionView, max_rows: usize) -> std::ops::Range<usize> {
    let total = view.candidates.len();
    let max_rows = max_rows.max(1).min(total.max(1));
    if total <= max_rows {
        return 0..total;
    }

    let selected = view.selected.unwrap_or(0).min(total - 1);
    let half = max_rows / 2;
    let start = selected.saturating_sub(half).min(total - max_rows);
    start..start + max_rows
}

struct MenuLineParts {
    label: String,
    padding: usize,
    description: String,
}

/// The visible text of a candidate, with one space per line ending.
struct MenuCandidateText<'a> {
    /// Single-line label.
    label: Cow<'a, str>,
    /// Single-line description.
    description: Cow<'a, str>,
    /// Whether to keep both ends of a truncated label.
    middle_fit_label: bool,
}

impl<'a> From<&'a Candidate> for MenuCandidateText<'a> {
    fn from(candidate: &'a Candidate) -> Self {
        Self {
            label: menu_single_line(&candidate.label),
            description: menu_single_line(&candidate.description),
            middle_fit_label: candidate.middle_fit_label,
        }
    }
}

fn menu_single_line(text: &str) -> Cow<'_, str> {
    if text.contains(['\r', '\n']) {
        Cow::Owned(text.replace("\r\n", " ").replace(['\r', '\n'], " "))
    } else {
        Cow::Borrowed(text)
    }
}

/// Content width after the menu's symmetric two-column margins.
fn menu_inner_width(terminal_width: usize) -> usize {
    if terminal_width < 4 {
        terminal_width
    } else {
        terminal_width - 4
    }
}

fn menu_line_parts(
    candidate: &MenuCandidateText<'_>,
    label_budget: usize,
    inner_width: usize,
) -> MenuLineParts {
    let label = if candidate.middle_fit_label {
        truncate_middle_to_width(&candidate.label, label_budget)
    } else {
        truncate_to_width(&candidate.label, label_budget)
    };
    let label_width = display_width(label.as_str());
    let remaining = inner_width.saturating_sub(label_width);

    let mut padding = 0;
    let mut description = String::new();
    if !candidate.description.is_empty() && 0 < remaining {
        padding = (label_budget.saturating_sub(label_width) + 2).min(remaining);
        let desc_budget = remaining.saturating_sub(padding);
        if 0 < desc_budget {
            description = truncate_to_width(&candidate.description, desc_budget);
        }
    }

    MenuLineParts {
        label,
        padding,
        description,
    }
}

/// Preserve a shared description column for identity labels, even when a
/// long identity could otherwise occupy the whole row.
fn menu_label_budget(candidates: &[MenuCandidateText<'_>], inner_width: usize) -> usize {
    let max_label = candidates
        .iter()
        .map(|candidate| display_width(&candidate.label))
        .max()
        .unwrap_or(0);
    let max_preview = candidates
        .iter()
        .filter(|candidate| candidate.middle_fit_label)
        .map(|candidate| display_width(&candidate.description))
        .max()
        .unwrap_or(0);
    // Leave room for a prefix, an omission marker and a useful suffix before
    // reserving up to one third of the row for a preview.
    let available_preview = inner_width.saturating_sub(8 + 2);
    let preview = max_preview.min(inner_width / 3).min(available_preview);
    let description_space = if preview == 0 { 0 } else { preview + 2 };
    max_label.min(inner_width - description_space)
}

pub(crate) fn render_menu(
    view: &CompletionView,
    theme: &Theme,
    terminal_width: usize,
    terminal_height: usize,
    mut semantics: Option<&mut Vec<tau_cli_term_raw::CompletionOption>>,
) -> StyledBlock {
    let max_rows = completion_menu_max_rows(terminal_height);
    let selected_style = resolve::resolve(theme, tau_themes::names::COMPLETION_SELECTED);
    let label_style = resolve::resolve(theme, tau_themes::names::COMPLETION_LABEL);
    let desc_style = resolve::resolve(theme, tau_themes::names::COMPLETION_DESC);

    let visible = visible_candidate_range(view, max_rows);
    let candidates: Vec<_> = view.candidates[visible.clone()]
        .iter()
        .map(MenuCandidateText::from)
        .collect();
    let inner_width = menu_inner_width(terminal_width);
    let label_budget = menu_label_budget(&candidates, inner_width);

    let mut spans: Vec<Span> = Vec::new();
    for (row, (i, candidate)) in visible.zip(&candidates).enumerate() {
        if 0 < row {
            spans.push(Span::plain("\n"));
        }

        let is_selected = view.selected == Some(i);
        let parts = menu_line_parts(candidate, label_budget, inner_width);

        if let Some(rows) = &mut semantics {
            rows.push(tau_cli_term_raw::CompletionOption {
                index: i,
                label: parts.label.clone(),
                column: if terminal_width < 4 { 0 } else { 2 },
                width: display_width(&parts.label),
                selected: is_selected,
            });
        }

        let line_text = if terminal_width < 4 {
            parts.label.clone()
        } else if parts.description.is_empty() {
            format!("  {}  ", parts.label)
        } else {
            format!(
                "  {}{:padding$}{}  ",
                parts.label,
                "",
                parts.description,
                padding = parts.padding,
            )
        };

        if terminal_width < 4 {
            spans.push(Span::plain(line_text));
        } else if is_selected {
            spans.push(Span::new(line_text, selected_style));
        } else {
            spans.push(Span::plain("  "));
            spans.push(Span::new(parts.label, label_style));
            if !parts.description.is_empty() {
                spans.push(Span::plain(format!(
                    "{:padding$}",
                    "",
                    padding = parts.padding
                )));
                spans.push(Span::new(parts.description, desc_style));
            }
            spans.push(Span::plain("  "));
        }
    }

    StyledBlock::new(StyledText::from(spans))
}

#[cfg(test)]
#[path = "completion_rule_tests.rs"]
mod completion_rule_tests;
#[cfg(test)]
mod render_tests;
