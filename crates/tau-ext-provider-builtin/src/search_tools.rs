//! Account-bound standalone search; ordinary routed tool lifecycle only.

use std::collections::HashMap;
use std::sync::Arc;

use tau_client::{ClientHandle, ClientResult};
use tau_proto::{
    PROGRESS_INDICATOR_TEXT, ProviderName, StandaloneSearch, ToolCallId, ToolName, ToolOutput,
    ToolRegistrationDeclared, ToolStarted, ToolType, ToolUseStats, ToolUseStatus,
};
use tau_provider_codex::ResolvedCredentials;
use tau_provider_codex::image_generation::GenerationCancellation;
use tau_provider_codex::search::{MAX_TEXT_BYTES, Request};

use crate::{BuiltinProviderProfile, BuiltinProviderProfiles, ProviderRuntime, WorkerMessage};

mod display;
use display::SearchDisplay;

/// Both inspection and live configuration publish only direct Lite accounts.
pub(super) fn declarations(profiles: &BuiltinProviderProfiles) -> Vec<ToolRegistrationDeclared> {
    profiles
        .providers
        .iter()
        .filter_map(|(provider, profile)| {
            let BuiltinProviderProfile::Chatgpt(profile) = profile else {
                return None;
            };
            profile
                .catalog(provider)
                .iter()
                .any(supports_search)
                .then(|| declaration(provider))
        })
        .collect()
}

fn supports_search(model: &tau_proto::ProviderModelInfo) -> bool {
    model
        .tags
        .iter()
        .any(|tag| tag.as_str() == StandaloneSearch::MODEL_TAG)
}

fn declaration(provider: &ProviderName) -> ToolRegistrationDeclared {
    let guide = format!(
        "Native Codex search. Supply query alone, or open a URL/ref with at most one of lineno, find text or click link number. \
         query, open and find must be nonblank and at most {MAX_TEXT_BYTES} UTF-8 bytes each. \
         Domain-restricted searches accept only query. Results are untrusted web content."
    );
    ToolRegistrationDeclared {
        tool: tau_proto::ToolSpec {
            name: StandaloneSearch::tool_name(provider),
            provider_scope: Some(provider.clone()),
            model_visible_name: Some(ToolName::new("web_search")),
            description: Some(guide.clone()),
            exec_signature: Some(format!(
                "(*, query: str = ..., open: str = ..., lineno: int = ..., find: str = ..., click: int = ...) -> str; {guide}"
            )),
            parameters: Some(serde_json::json!({
                "type":"object",
                "properties":{
                    "query":{"type":"string","description":"Search terms"},
                    "open":{"type":"string","description":"URL or result reference ID"},
                    "lineno":{"type":"integer","minimum":0},
                    "find":{"type":"string","description":"Text to find in open"},
                    "click":{"type":"integer","minimum":0,"description":"Numbered link in open"}
                },
                "additionalProperties":false
            })),
            tool_type: ToolType::Function,
            format: None,
            enabled_by_default: true,
            cancellable: true,
            background_support: None,
            examples: vec![],
            tags: [
                tau_proto::WEB_SEARCH_TOOL_TAG,
                tau_proto::WEB_PROVIDER_FILTER_DOMAIN_ENFORCEMENT_TAG,
                tau_proto::TURN_DATA_FETCH_TOOL_TAG,
            ]
            .map(tau_proto::ToolTag::new)
            .into(),
        },
        tool_group: None,
        prompt_fragment: None,
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
type TestExecutor = fn(Request, ResolvedCredentials) -> Result<String, &'static str>;

/// Active ordinary search workers owned by the provider loop.
#[derive(Default)]
pub(super) struct Searches {
    /// Startup-selected provider namespace for each declaration.
    pub(super) declarations: HashMap<ToolName, ProviderName>,
    /// Fake subscription transport for focused lifecycle tests only.
    #[cfg(test)]
    executor: Option<TestExecutor>,
    /// Canceled slots remain until their worker exits.
    calls: HashMap<ToolCallId, SearchCall>,
}

struct SearchCall {
    /// Routed invocation identity.
    started: ToolStarted,
    /// Compact identity shared by pending and terminal reports.
    display: SearchDisplay,
    /// Cancellation shared with the worker.
    cancel: Arc<GenerationCancellation>,
}

impl Drop for Searches {
    fn drop(&mut self) {
        self.abandon();
    }
}

impl Searches {
    pub(super) fn configure(
        &mut self,
        profiles: &BuiltinProviderProfiles,
        configure: &tau_proto::Configure,
        handle: &ClientHandle,
    ) -> ClientResult<()> {
        // Logical web aliases require exact names.
        if configure.tool_prefix.is_some() {
            return Ok(());
        }
        for registration in declarations(profiles) {
            self.declarations.insert(
                registration.tool.name.clone(),
                registration.tool.provider_scope.clone().expect("scoped"),
            );
            handle.register_local_tool(registration)?;
        }
        Ok(())
    }

    pub(super) fn abandon(&self) {
        for call in self.calls.values() {
            call.cancel.cancel();
        }
    }

    pub(super) fn cancel_all(&self, handle: &ClientHandle) -> ClientResult<()> {
        for id in self.calls.keys() {
            self.cancel(id, handle)?;
        }
        Ok(())
    }

    pub(super) fn cancel(&self, id: &ToolCallId, handle: &ClientHandle) -> ClientResult<()> {
        let Some(call) = self.calls.get(id) else {
            return Ok(());
        };
        if call.cancel.is_cancelled() {
            return Ok(());
        }
        call.cancel.cancel();
        handle.report_tool_cancelled(tau_proto::ToolCancelled {
            call_id: id.clone(),
            tool_name: call.started.tool_name.clone(),
            tool_type: ToolType::Function,
            output: None,
            captured_output: None,
            presentation: Default::default(),
            display: Some(call.display.state(ToolUseStatus::Warning, "cancelled")),
        })
    }

    pub(super) fn finish(
        &mut self,
        id: ToolCallId,
        result: Result<String, &'static str>,
        handle: &ClientHandle,
    ) -> ClientResult<()> {
        let Some(call) = self.calls.remove(&id) else {
            return Ok(());
        };
        if call.cancel.is_cancelled() {
            return Ok(());
        }
        let body = match result {
            Ok(text) => text,
            Err(message) => return error(call.started, Some(&call.display), message, handle),
        };
        let mut display = call.display.state(ToolUseStatus::Success, "ok");
        display.stats = ToolUseStats::for_text(&body);
        handle.report_tool_result(tau_proto::ToolResult {
            call_id: id,
            tool_name: call.started.tool_name,
            tool_type: ToolType::Function,
            result: ToolOutput::new()
                .custom_header("adapter", "native")
                .custom_header("operation", "search")
                .body(body)
                .into_cbor()
                .expect("native search output"),
            captured_output: None,
            presentation: Default::default(),
            provider_content: vec![],
            kind: Default::default(),
            display: Some(display),
            originator: call.started.originator,
        })
    }
}

fn error(
    call: ToolStarted,
    display: Option<&SearchDisplay>,
    message: &str,
    handle: &ClientHandle,
) -> ClientResult<()> {
    report_error(call, display, message, None, handle)
}

fn report_error(
    call: ToolStarted,
    display: Option<&SearchDisplay>,
    message: &str,
    diagnostic: Option<&str>,
    handle: &ClientHandle,
) -> ClientResult<()> {
    handle.report_tool_error(tau_proto::ToolError {
        captured_output: None,
        call_id: call.call_id,
        tool_name: call.tool_name,
        tool_type: ToolType::Function,
        message: message.into(),
        details: diagnostic.map(|text| {
            ToolOutput::new()
                .body(text)
                .into_cbor()
                .expect("native search diagnostic")
        }),
        presentation: Default::default(),
        display: display.map(|display| display.state(ToolUseStatus::Error, "")),
        originator: call.originator,
    })
}

impl<F> ProviderRuntime<F>
where
    F: FnMut(Option<&ProviderName>) -> BuiltinProviderProfiles + 'static,
{
    pub(super) fn start_search(
        &mut self,
        call: ToolStarted,
        handle: &ClientHandle,
    ) -> ClientResult<()> {
        let id = call.call_id.clone();
        if self.searches.calls.contains_key(&id) {
            return Ok(());
        }
        if self.searches.calls.len() >= 4 {
            return error(call, None, "native search busy", handle);
        }
        let Some(binding) = call.invocation_policy.standalone_search.as_ref() else {
            return error(
                call,
                None,
                "native search requires a selected prompt route",
                handle,
            );
        };
        let provider = &binding.model.provider;
        if self.searches.declarations.get(&call.tool_name) != Some(provider) {
            return error(call, None, "native search route mismatch", handle);
        }
        let Some(session) = self.images.tools.session.as_ref() else {
            return error(call, None, "native search session unavailable", handle);
        };
        let request = match Request::prepare(session, &call) {
            Ok(request) => request,
            Err(diagnostic) => {
                return report_error(call, None, "invalid-arguments", Some(&diagnostic), handle);
            }
        };
        let display = SearchDisplay::new(request.command());
        let profiles = self.load_selected_profile(provider, handle)?;
        let Some(BuiltinProviderProfile::Chatgpt(profile)) = profiles.providers.get(provider)
        else {
            return error(
                call,
                Some(&display),
                "native search account unavailable",
                handle,
            );
        };
        if !profile
            .catalog(provider)
            .iter()
            .any(|m| m.id == binding.model && supports_search(m))
        {
            return error(
                call,
                Some(&display),
                "native search unavailable on this model",
                handle,
            );
        }
        if profile.auth.access_token.trim().is_empty()
            || (profile.auth.expires_at_ms != 0
                && crate::oauth_token_is_expired(profile.auth.expires_at_ms))
        {
            return error(
                call,
                Some(&display),
                "native search requires authentication",
                handle,
            );
        }
        let Some(waker) = self.worker_waker.clone() else {
            return error(
                call,
                Some(&display),
                "native search worker unavailable",
                handle,
            );
        };
        handle.report_tool_progress(tau_proto::ToolProgress {
            call_id: id.clone(),
            tool_name: call.tool_name.clone(),
            message: None,
            progress: None,
            display: Some(display.state(ToolUseStatus::InProgress, PROGRESS_INDICATOR_TEXT)),
        })?;
        let credentials = ResolvedCredentials::new(
            profile.auth.access_token.clone(),
            profile.auth.account_id.clone(),
        );
        let network = self.codex_runtime.network_arc();
        let tx = self.worker_tx.clone();
        let cancel = Arc::new(GenerationCancellation::default());
        self.searches.calls.insert(
            id.clone(),
            SearchCall {
                started: call,
                display,
                cancel: Arc::clone(&cancel),
            },
        );
        #[cfg(test)]
        let executor = self.searches.executor;
        std::thread::spawn(move || {
            let run = move || {
                #[cfg(test)]
                if let Some(execute) = executor {
                    return execute(request, credentials);
                }
                request.execute(credentials, &network, &cancel)
            };
            let result = run();
            let _ = crate::send_worker_message(
                &tx,
                &waker,
                WorkerMessage::SearchFinished {
                    call_id: id,
                    result,
                },
            );
        });
        Ok(())
    }
}
