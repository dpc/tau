//! Nested tool discovery for exclusive exec prompts. No global registration or
//! direct selector.
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use tau_config::settings::{Codemode, CodemodeSelection, Interpreter};
use tau_proto::{ToolGroupName, ToolSpec, ToolStarted};

use super::catalog_window::{ExecCatalog, ExecCatalogEntry};
use super::*;

pub(super) const BACKING: &str = "__tau_exec_discovery";
pub(super) const NAME: &str = "tool";
pub(super) const SUFFIX: &str = "(*, query: str) -> str";

pub(super) fn spec() -> ToolSpec {
    ToolSpec {
        name: ToolName::new(BACKING),
        model_visible_name: Some(ToolName::new(NAME)),
        tool_type: ToolType::Function,
        exec_signature: Some(SUFFIX.into()),
        description: Some("Find granted exec tools by family, exact name or keywords.".into()),
        parameters: Some(
            serde_json::json!({"type":"object","properties":{"query":{"type":"string"}},"required":["query"],"additionalProperties":false}),
        ),
        cancellable: false,
        provider_scope: None,
        format: None,
        tags: vec![],
        enabled_by_default: false,
        background_support: Some(tau_proto::BackgroundSupport::Never),
        examples: vec![],
    }
}

fn family<'a>(name: &'a str, spec: &ToolSpec, group: Option<&'a ToolGroupName>) -> Option<&'a str> {
    if matches!(
        name,
        "skill" | "cancel" | "message" | "self_info" | "papercut" | "blob_import" | "blob_export"
    ) || (name.ends_with("_blob_import") && spec.tags.iter().any(|t| t.as_str() == "blob:read"))
        || (name.ends_with("_blob_export") && spec.tags.iter().any(|t| t.as_str() == "blob:write"))
        || spec
            .tags
            .iter()
            .any(|t| t.as_str() == "tool:core" || t.as_str().starts_with("shell:"))
    {
        return None;
    }
    // Use the configured group for discovery, but never use the display-only
    // fallback to grant tools. Inline placement is independent of both.
    if let Some(group) = group {
        return Some(group.as_str());
    }
    Some(match name {
        "status" | "request_attention" => "work_status",
        n if n.starts_with("papercut_") => "papercuts",
        "generate_image" => "media",
        "route" => "session",
        "timer" => "timer",
        _ => name
            .split_once('_')
            .map(|p| p.0)
            .filter(|p| !p.is_empty())
            .unwrap_or("other"),
    })
}

fn is_shell_signature(spec: &ToolSpec) -> bool {
    spec.tags.iter().any(|tag| {
        matches!(
            tag.as_str(),
            "shell:exec:generic" | "shell:exec:shell_command"
        )
    })
}

impl ExecCatalog {
    pub(super) fn shell_guidance_alias(&self) -> Option<&str> {
        if self.interpreter != Interpreter::Python {
            return None;
        }
        self.aliases
            .get_key_value("exec_command")
            .filter(|(_, entry)| is_shell_signature(&entry.spec))
            .or_else(|| {
                self.aliases
                    .iter()
                    .find(|(_, entry)| is_shell_signature(&entry.spec))
            })
            .map(|(alias, _)| alias.as_str())
    }

    pub(super) fn display_signature<'a>(
        &self,
        entry: &'a ExecCatalogEntry,
        shell_guidance: bool,
    ) -> Cow<'a, str> {
        let signature = entry.signature.as_str();
        if self.interpreter != Interpreter::Python || !is_shell_signature(&entry.spec) {
            return signature.into();
        }

        // In 35,821 shell snippets, 20.3% referred to shell_process_facts;
        // no literal output_retention references were found. Keep the exit
        // check at the call site because a failed process is not a failed call.
        // Defer retention and update shapes only when exact lookup can recover
        // the full declaration. Match the ext-shell signature tail, not
        // aliases.
        let mut signature = if self.discovery.is_some()
            && let Some((result, updates)) = signature.split_once("; update: ")
            && updates.starts_with("{text: str, ")
            && let Some((common, _)) = result.split_once(", output_retention: {")
        {
            Cow::Owned(format!("{common}, output_retention: {{...}}}}"))
        } else {
            Cow::Borrowed(signature)
        };
        if shell_guidance {
            signature.to_mut().push_str(
                " Nonzero exit isn't a `ToolError`; check `shell_process_facts.exit_code`.",
            );
        }
        signature
    }

    pub(super) fn deferred(&self) -> BTreeMap<&str, &str> {
        if self.discovery.is_none() {
            return BTreeMap::new();
        }
        self.aliases
            .iter()
            .filter_map(|(name, entry)| {
                family(name, &entry.spec, entry.group.as_ref())
                    .map(|family| (name.as_str(), family))
            })
            .collect()
    }

    pub(super) fn baseline(&self) -> super::catalog_window::Baseline {
        let hidden = self.deferred();
        let shell_guidance = self.shell_guidance_alias();
        let mut full = Vec::new();
        let mut lines = Vec::new();
        for (name, entry) in &self.aliases {
            full.push(entry.signature.as_str());
            if !hidden.contains_key(name.as_str()) {
                lines.push(self.display_signature(entry, shell_guidance == Some(name)));
            }
        }
        full.sort_unstable();
        lines.extend(self.discovery.as_deref().map(Cow::Borrowed));
        lines.sort_unstable();
        let mut display = lines.join("\n");
        let mut media = self.media.clone();
        if self.discovery.is_some() {
            let hidden_channel = hidden.contains_key("channel_action");
            let groups = families(
                hidden
                    .into_values()
                    .chain((!media.is_empty()).then_some("media")),
            );
            if !groups.is_empty() {
                display.push_str("\nMore families: ");
                display.push_str(&groups);
            }
            if self.aliases.contains_key("message") && hidden_channel {
                display.push_str("\nFor native message options, look up =channel_action.");
            }
            media.clear();
        }
        super::catalog_window::Baseline {
            full: full.join("\n"),
            display,
            media,
        }
    }
}

pub(super) fn media_help(interpreter: Interpreter, media: &[tau_proto::ToolMedia]) -> String {
    use tau_proto::ToolMedia;
    let mut lines = vec![];
    match interpreter {
        Interpreter::Python => {
            if media.contains(&ToolMedia::Image) {
                lines.extend(["", PYTHON_IMAGE]);
            }
            if media.contains(&ToolMedia::Audio) {
                lines.push(PYTHON_AUDIO);
            }
            if !lines.is_empty() {
                lines.push(PYTHON_DELIVERY);
            }
        }
        Interpreter::Scheme => {
            if media.contains(&ToolMedia::Image) {
                lines.extend(["", SCHEME_IMAGE]);
            }
            if media.contains(&ToolMedia::Audio) {
                lines.extend(["", SCHEME_AUDIO]);
            }
        }
    }
    lines.join("\n")
}

fn families<'a>(names: impl Iterator<Item = &'a str>) -> String {
    names
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>()
        .join(", ")
}

impl Harness {
    pub(super) fn discovery_enabled(
        &self,
        selection: CodemodeSelection,
        specs: &[ToolSpec],
    ) -> bool {
        selection.mode == Codemode::ExecOnly
            && !specs.iter().any(|s| {
                s.name.as_str() == BACKING || self.tool_model_visible_name(s).as_str() == NAME
            })
    }

    pub(super) fn discovery_line(
        &self,
        selection: CodemodeSelection,
        specs: &[ToolSpec],
    ) -> Option<String> {
        if !self.discovery_enabled(selection, specs) {
            return None;
        }
        let line = match selection.interpreter {
            Interpreter::Python => format!(
                "tool{SUFFIX}; print(await tools.tool(query=\"…\")) for family signatures, exact name details (=name) or keywords. Start independent work first."
            ),
            Interpreter::Scheme => format!(
                "tool: {SUFFIX}; (wait ((import-tool \"functions\" \"tool\") 'query \"…\")) for family signatures, exact name details (=name) or keywords."
            ),
        };
        Some(line)
    }

    pub(super) fn discover(&self, cid: &AgentId, outer: &ToolCallId, query: &str) -> String {
        if query.len() > 1024 || query.split_whitespace().count() > 32 {
            return "Use up to 32 keywords and 1024 bytes.".into();
        }
        let runtime = &self.prompt_coordination.prompt_runtime;
        let Some(prompt) = runtime.tool_call_prompt(outer) else {
            return "Exec prompt retired.".into();
        };
        let Some(specs) = runtime.tool_specs.get(prompt) else {
            return "Exec prompt retired.".into();
        };

        // Intersect the frozen prompt with one live projection, including all
        // the connection and per-agent checks performed by actual invocations.
        let exact = query.trim().strip_prefix('=');
        let selected = self.selected_backings(cid);
        let candidates = specs
            .iter()
            .filter(|spec| self.exec_catalog_candidate(spec));
        let resolve = |spec| {
            let name = self.tool_model_visible_name(spec);
            let target = self
                .resolve_exec_target(cid, outer, name, None, selected.as_deref())
                .ok()?;
            let group = self
                .tool_routing
                .registry
                .resolve_provider(spec.name.as_str())
                .and_then(|provider| provider.tool_group.as_ref())
                .map(|group| &group.name);
            Some(Entry {
                kind: EntryKind::Tool(name.as_str()),
                group: family(name.as_str(), spec, group),
                signature: target.signature(self, name),
                description: spec.description.as_deref().unwrap_or(""),
            })
        };
        // A forced exact hit needs no other signatures. On a miss, retain
        // the ordinary fallback listing of currently available families.
        if let Some(alias) = exact
            && let Some(entry) = candidates
                .clone()
                .find(|spec| self.tool_model_visible_name(spec).as_str() == alias)
                .and_then(resolve)
        {
            return lookup(&[entry], query);
        }
        let mut entries = candidates.filter_map(resolve).collect::<Vec<_>>();
        let media = [tau_proto::ToolMedia::Image, tau_proto::ToolMedia::Audio]
            .into_iter()
            .filter(|kind| {
                self.checked_print_target(cid, outer, *kind, selected.as_deref())
                    .is_ok()
            })
            .collect::<Vec<_>>();
        if !media.is_empty() {
            entries.push(Entry {
                kind: EntryKind::Media,
                group: Some("media"),
                signature: media_help(self.prompt_selection(prompt).interpreter, &media)
                    .trim()
                    .to_owned(),
                description: "",
            });
        }
        entries.sort_by_key(|e| e.kind);
        lookup(&entries, query)
    }

    /// Handle only starts admitted for this model's nested operation.
    pub(crate) fn dispatch_discovery(&mut self, start: &ToolStarted) -> bool {
        if start.tool_name.as_str() != BACKING
            || start.model_visible_name.as_ref().map(ToolName::as_str) != Some(NAME)
        {
            return false;
        }
        let Some(cid) = self
            .live_exec_internal_owner(&start.call_id, BACKING)
            .cloned()
        else {
            return false;
        };
        let Some(outer) = self.exec_child_parent_call_id(&start.call_id) else {
            return false;
        };
        let Some(query) = tau_proto::cbor_text_field(&start.arguments, "query") else {
            return false;
        };
        let answer = self.discover(&cid, &outer, &query);
        self.finish_harness_owned_tool_with_cbor_result(
            &cid,
            start.call_id.clone(),
            ToolName::new(NAME),
            ToolType::Function,
            CborValue::Text(answer),
            None,
        );
        true
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Ord, PartialOrd)]
enum EntryKind<'a> {
    Media,
    Tool(&'a str),
}

struct Entry<'a> {
    kind: EntryKind<'a>,
    group: Option<&'a str>,
    signature: String,
    description: &'a str,
}

fn lookup(entries: &[Entry<'_>], query: &str) -> String {
    let query = query.trim();
    let exact = query.strip_prefix('=');
    let q = query.to_lowercase();
    let words = q.split_whitespace().collect::<BTreeSet<_>>();
    let mut matches = vec![];
    #[derive(Clone, Copy, PartialEq, Eq, Ord, PartialOrd)]
    enum Rank {
        Keywords(usize),
        Name,
        Family,
        ExactFamily,
    }
    let mut best = Rank::Keywords(0);
    let mut alias = false;
    for entry in entries {
        let named = entry.kind == EntryKind::Tool(exact.unwrap_or(query));
        alias |= named;
        let score = if exact.is_some() {
            if !named {
                continue;
            }
            Rank::Name
        // Registered group names are case-sensitive. Prefer an exact spelling,
        // without taking case-insensitive discovery away from callers.
        } else if entry.group == Some(query) {
            Rank::ExactFamily
        } else if entry.group.is_some_and(|g| g.eq_ignore_ascii_case(query)) {
            Rank::Family
        } else if named {
            Rank::Name
        } else {
            let hay = match entry.kind {
                EntryKind::Media => entry.signature.to_lowercase(),
                EntryKind::Tool(name) => format!(
                    "{name} {} {}",
                    entry.group.unwrap_or_default(),
                    entry.description
                )
                .to_lowercase(),
            };
            Rank::Keywords(words.iter().filter(|word| hay.contains(**word)).count())
        };
        if best < score {
            best = score;
            matches.clear();
        }
        if score > Rank::Keywords(0) && score == best {
            matches.push(entry);
        }
    }
    let mut text = String::new();
    if matches.is_empty() {
        text = format!(
            "Families: {}",
            families(entries.iter().filter_map(|e| e.group))
        );
    }
    let family_match = matches!(best, Rank::Family | Rank::ExactFamily);
    let detail = matches.len() == 1 && (!family_match || matches[0].kind == EntryKind::Tool(query));
    for entry in &matches {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&entry.signature);
        if detail && !entry.description.is_empty() {
            text.push('\n');
            text.push_str(entry.description);
        }
        if text.len() > 15000 {
            break;
        }
    }
    if family_match && alias && !detail {
        text.push_str(&format!("\nUse ={query} for the exact tool."));
    } else if matches.len() > 1 && !family_match {
        text.push_str("\nUse an exact name for details.");
    }
    if text.len() > 15000 {
        text.truncate(text.floor_char_boundary(15000));
        text.push_str("\nTruncated; narrow by name.");
    }
    text
}

const PYTHON_IMAGE: &str = r#"Use `image(key, *, mode="high", region=None)` (alias `print_image(key, ...)`) for PNG, JPEG or WebP. Use `mode="overview"` for coarse inspection or `region={"x":0,"y":0,"width":512,"height":512}` to crop in oriented source pixels."#;
const PYTHON_AUDIO: &str = r#"Use `audio(key)` for WAV, MP3, M4A, WebM or Ogg including Opus (up to 8 MiB). The whole file including metadata goes to the provider."#;
const PYTHON_DELIVERY: &str = r#"Media helpers return None and add a numbered label, or raise. Successful snippets deliver up to four media items after text, in order, including in background."#;
const SCHEME_IMAGE: &str = r#"Use `(print-image key)` for PNG, JPEG or WebP; optional `'mode "overview"` or `'region (object 'x 0 'y 0 'width 512 'height 512)` for an oriented pixel crop. Up to four media items per successful snippet."#;
const SCHEME_AUDIO: &str = r#"Use `(audio key)` for WAV, MP3, M4A, WebM or Ogg including Opus, up to 8 MiB including metadata. The provider receives the whole file. Up to four media items per successful snippet."#;
