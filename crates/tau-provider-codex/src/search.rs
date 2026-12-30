//! Single-attempt command-only client for private Codex standalone search.

use std::borrow::Cow;
use std::net::ToSocketAddrs;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use tau_proto::{ProviderWebSearchAccess, ToolStarted};
use tokio::runtime::{Builder as RuntimeBuilder, Runtime};

use crate::ResolvedCredentials;
use crate::image_generation::GenerationCancellation;

#[cfg(test)]
mod tests;

/// Maximum UTF-8 byte length of each standalone search text argument.
pub const MAX_TEXT_BYTES: usize = 4096;

/// Tool arguments for one command. No raw provider settings or history.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    /// Search terms.
    query: Option<String>,
    /// Page URL or reference from a previous result.
    open: Option<String>,
    /// Optional line for an open.
    lineno: Option<u64>,
    /// Text pattern within the requested page.
    find: Option<String>,
    /// Link number on the requested page.
    click: Option<u64>,
}

impl Arguments {
    fn command(self, restricted: bool) -> Result<Command, Cow<'static, str>> {
        for (field, text) in [
            ("query", self.query.as_deref()),
            ("open", self.open.as_deref()),
            ("find", self.find.as_deref()),
        ] {
            if let Some(text) = text {
                if text.len() > MAX_TEXT_BYTES {
                    return Err(
                        format!("{field} must be at most {MAX_TEXT_BYTES} UTF-8 bytes").into(),
                    );
                }
                if text.trim().is_empty() {
                    return Err(format!("{field} must not be empty or whitespace-only").into());
                }
            }
        }
        // Filters constrain search results. Do not assume they also
        // constrain opaque references or page navigation.
        match (self.query, self.open, self.lineno, self.find, self.click) {
            (Some(query), None, None, None, None) => Ok(Command::Query(query)),
            _ if restricted => Err("domain-restricted searches accept only query".into()),
            (None, Some(page), None, Some(pattern), None) => Ok(Command::Find { page, pattern }),
            (None, Some(page), None, None, Some(link)) => Ok(Command::Click { page, link }),
            (None, Some(page), line, None, None) => Ok(Command::Open { page, line }),
            _ => {
                Err("supply query alone, or open with at most one of lineno, find or click".into())
            }
        }
    }
}

/// Validated standalone search command, shared by presentation and transport.
pub enum Command {
    /// Search for the given query.
    Query(String),
    /// Open a page, optionally at a specific line.
    Open {
        /// Page URL or result reference.
        page: String,
        /// Requested line, if any.
        line: Option<u64>,
    },
    /// Find text in a page.
    Find {
        /// Page URL or result reference.
        page: String,
        /// Text to find.
        pattern: String,
    },
    /// Follow a numbered link.
    Click {
        /// Page URL or result reference.
        page: String,
        /// Requested link number.
        link: u64,
    },
}

impl Command {
    fn to_wire(&self) -> Value {
        match self {
            Self::Query(query) => json!({"search_query":[{"q":query}]}),
            Self::Open { page, line } => {
                let mut op = json!({"ref_id":page});
                if let Some(line) = line {
                    op["lineno"] = json!(line);
                }
                json!({"open":[op]})
            }
            Self::Find { page, pattern } => json!({"find":[{"ref_id":page,"pattern":pattern}]}),
            Self::Click { page, link } => json!({"click":[{"ref_id":page,"id":link}]}),
        }
    }
}

/// Bound request; no provider secrets or transcript.
pub struct Request {
    /// Request envelope without the command.
    envelope: Value,
    /// Validated command that will be serialized on submission.
    command: Command,
}

impl Request {
    /// Return the command accepted by request validation.
    pub fn command(&self) -> &Command {
        &self.command
    }

    /// Bind settings and a stable per-agent thread id, or explain why the call
    /// was rejected without echoing its arguments or local session name.
    pub fn prepare(
        session: &tau_proto::SessionId,
        call: &ToolStarted,
    ) -> Result<Self, Cow<'static, str>> {
        let policy = &call.invocation_policy;
        let binding = policy
            .standalone_search
            .as_ref()
            .ok_or("native search requires a selected prompt route")?;
        let command = call
            .arguments
            .deserialized::<Arguments>()
            .map_err(|_| "expected query, open and find as text; lineno and click as nonnegative integers; no other fields")?
            .command(policy.allowed_web_domains.is_some())?;
        let mut settings =
            json!({"external_web_access":binding.access == ProviderWebSearchAccess::Live});
        if let Some(size) = binding.context_size {
            settings["search_context_size"] = json!(size);
        }
        if let Some(domains) = &policy.allowed_web_domains {
            if domains.is_empty() {
                return Err(
                    "domain-restricted searches require a nonempty domain allowlist".into(),
                );
            }
            settings["filters"] = json!({"allowed_domains":domains});
        }
        let thread = serde_json::to_vec(&(session, &call.agent_id))
            .map_err(|_| "could not encode the native search thread id")?;
        let id = blake3::hash(&thread).to_hex();
        Ok(Self {
            envelope: json!({"id": &id[..32],"model":binding.model.model,"settings":settings,"max_output_tokens":8192}),
            command,
        })
    }

    /// Submit exactly once under the selected account and immutable network
    /// policy.
    pub fn execute(
        self,
        credentials: ResolvedCredentials,
        network: &tau_provider::OutboundNetworkPolicy,
        cancel: &GenerationCancellation,
    ) -> Result<String, &'static str> {
        self.execute_at(credentials, network, cancel, crate::DEFAULT_BASE_URL)
    }

    fn execute_at(
        self,
        credentials: ResolvedCredentials,
        network: &tau_provider::OutboundNetworkPolicy,
        cancel: &GenerationCancellation,
        base: &str,
    ) -> Result<String, &'static str> {
        let url = format!("{base}/codex/alpha/search");
        let mut body = self.envelope;
        body["commands"] = self.command.to_wire();
        static DNS_SLOTS: LazyLock<Arc<tokio::sync::Semaphore>> =
            LazyLock::new(|| Arc::new(tokio::sync::Semaphore::new(DNS_LIMIT)));
        let resolver = SearchDns {
            slots: Arc::clone(&DNS_SLOTS),
            lookup: |name: reqwest::dns::Name| {
                Ok(Box::new((name.as_str(), 0).to_socket_addrs()?) as reqwest::dns::Addrs)
            },
        };
        let client = network
            .client_for_without_retries_with_resolver(&url, Arc::new(resolver))
            .map_err(|_| "search network unavailable")?;

        let mut post = client
            .post(url)
            .bearer_auth(credentials.access_token)
            .header("originator", "tau")
            .header("accept", "application/json")
            .header("content-type", "application/json")
            .body(body.to_string());
        if let Some(account) = credentials.account_id {
            post = post.header("chatgpt-account-id", account);
        }
        run_search(post, cancel, Duration::from_secs(45))
    }
}

const DNS_LIMIT: usize = 4;

/// Bound queued as well as running lookups. Tokio's blocking thread limit
/// alone leaves an unbounded queue behind stalled OS calls.
struct SearchDns<F> {
    /// Shared across clients, even after their requests have been canceled.
    slots: Arc<tokio::sync::Semaphore>,
    /// Synchronous OS lookup, replaced by a stalled lookup in tests.
    lookup: F,
}

impl<F> reqwest::dns::Resolve for SearchDns<F>
where
    F: Fn(reqwest::dns::Name) -> std::io::Result<reqwest::dns::Addrs>
        + Clone
        + Send
        + Sync
        + 'static,
{
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let slots = self.slots.clone();
        let lookup = self.lookup.clone();
        Box::pin(async move {
            let permit = slots.acquire_owned().await?;
            Ok(tokio::task::spawn_blocking(move || {
                let _permit = permit;
                lookup(name)
            })
            .await??)
        })
    }
}

fn run_search(
    post: reqwest::RequestBuilder,
    cancel: &GenerationCancellation,
    timeout: Duration,
) -> Result<String, &'static str> {
    // Dropping a per-call runtime would join any stuck getaddrinfo, pinning
    // a search slot after cancellation or timeout. Keep DNS separate from
    // inference and cap blocking threads at the four search worker slots.
    static RUNTIME: LazyLock<std::io::Result<Runtime>> = LazyLock::new(|| {
        RuntimeBuilder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(DNS_LIMIT)
            .thread_name("tau-search")
            .enable_all()
            .build()
    });
    let runtime = RUNTIME.as_ref().map_err(|_| "search runtime unavailable")?;
    runtime.block_on(async {
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err("native search cancelled"),
            result = tokio::time::timeout(timeout, submit(post)) => {
                result.map_err(|_| "native search timed out")?
            }
        }
    })
}

#[derive(Deserialize)]
struct Response {
    /// Provider-formatted untrusted web content, including reference IDs.
    output: String,
}

async fn submit(request: reqwest::RequestBuilder) -> Result<String, &'static str> {
    let mut response = request
        .send()
        .await
        .map_err(|_| "native search transport failed")?;
    match response.status().as_u16() {
        200..=299 => {}
        401 | 403 => return Err("native search unauthorized"),
        429 => return Err("native search rate limited"),
        _ => return Err("native search refused"),
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| "native search read failed")?
    {
        if body.len().saturating_add(chunk.len()) > 1024 * 1024 {
            return Err("native search response too large");
        }
        body.extend_from_slice(&chunk);
    }
    let Response { output } =
        serde_json::from_slice(&body).map_err(|_| "invalid native search response")?;
    if output.trim().is_empty() || output.len() > 64 * 1024 {
        return Err("empty or oversized native search result");
    }
    Ok(output)
}
