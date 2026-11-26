//! Response previews backed by the same durable replies as the editor and
//! clipboard.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;

use tau_cli_term::{ArgCompleter, CompletionItem, TermHandle};
use tau_proto::AgentId;
use tau_session_inspect::AgentResponses;
use tau_term_screen::truncate_to_width;

use super::InputRoutingState;

// Only check for a new checkpoint while an unselected completion is active.
const CHECKPOINT_POLL_INTERVAL: Duration = Duration::from_millis(100);
// The renderer trims these descriptions further to the actual terminal width.
const MAX_PREVIEW_BYTES: usize = 4096;
const MAX_AGENT_LABEL_WIDTH: usize = 12;

/// The existing newest-relative index, or the exact journal occurrence inserted
/// by completion.
pub(super) enum ResponseSelector {
    /// Zero is the newest response on the selected branch.
    Relative(usize),
    /// An exact response in the currently selected agent's durable journal.
    Durable {
        /// Owner of the journal, since sequences are scoped to an agent.
        agent_id: AgentId,
        /// Durable provider-response sequence.
        seq: u64,
    },
}

impl ResponseSelector {
    /// Parses the optional response selector used by editing and export.
    pub(super) fn parse(argument: &str) -> Option<Self> {
        if argument.is_empty() {
            return Some(Self::Relative(0));
        }
        if let Some((agent, seq)) = argument.split_once('/') {
            return Some(Self::Durable {
                agent_id: AgentId::parse(agent).ok()?,
                seq: seq.parse().ok()?,
            });
        }
        argument.parse().ok().map(Self::Relative)
    }

    /// Resolves the selector without rebinding a completed response to a
    /// different occurrence.
    pub(super) fn resolve<'a>(&self, replies: &'a AgentResponses) -> Result<&'a str, String> {
        match self {
            Self::Relative(index) => replies
                .newest_first()
                .nth(*index)
                .map(|(_, text)| text)
                .ok_or_else(|| format!("response index {index} is out of range")),
            Self::Durable { agent_id, seq } if agent_id == &replies.agent_id => replies
                .newest_first()
                .find_map(|(candidate, text)| (*seq == candidate).then_some(text))
                .ok_or_else(|| format!("response {agent_id}/{seq} is not on the selected branch")),
            Self::Durable { agent_id, seq } => Err(format!(
                "response {agent_id}/{seq} belongs to a different agent"
            )),
        }
    }
}

/// Resolves the durable chat root consistently for editing and completion.
pub(super) fn conversation_agents_dir(dirs: &tau_config::settings::TauDirs) -> PathBuf {
    dirs.state_dir
        .clone()
        .unwrap_or_else(tau_session_inspect::default_state_dir)
        .join("agents")
}

/// Owns the attachment's background chat loader and closes it on detach.
pub(super) struct EditPromptCompletion {
    /// Shared callback state; the callback holds only a weak reference.
    source: Option<Arc<Source>>,
    /// Worker that loads durable chats off the input thread.
    worker: Option<JoinHandle<()>>,
}

/// Input-side endpoint of the chat loader.
struct Source {
    /// Single wake slot coalescing changes while the worker is busy.
    wake: mpsc::SyncSender<()>,
    /// Latest requested menu and matching rows, if the worker finished.
    menu: Arc<Mutex<Menu>>,
    /// Current menu generation and guarded refresh handle.
    term: TermHandle,
    /// Shared selection and memory-only agent metadata.
    routing: InputRoutingState,
}

#[derive(Default)]
struct Menu {
    /// Selected agent and input generation whose rows were requested.
    request: Option<Request>,
    /// Rows for the request; empty on load failure, absent while loading.
    items: Option<Vec<CompletionItem>>,
}

#[derive(Clone, Eq, PartialEq)]
struct Request {
    /// Durable journal to read.
    agent_id: AgentId,
    /// Editor generation to which the preview belongs.
    generation: u64,
}

impl EditPromptCompletion {
    /// Starts a worker that reads a durable journal only when asked for
    /// suggestions.
    pub(super) fn new(term: TermHandle, routing: InputRoutingState, agents_dir: PathBuf) -> Self {
        let (wake, rx) = mpsc::sync_channel(1);
        let menu = Arc::new(Mutex::new(Menu::default()));
        let worker = {
            let menu = menu.clone();
            let term = term.clone();
            std::thread::spawn(move || load_previews(&agents_dir, &term, &menu, rx))
        };
        Self {
            source: Some(Arc::new(Source {
                wake,
                menu,
                term,
                routing,
            })),
            worker: Some(worker),
        }
    }

    /// Returns the nonblocking callback for the command's first argument.
    pub(super) fn completer(&self) -> ArgCompleter {
        let source = Arc::downgrade(self.source.as_ref().expect("edit-prompt completion source"));
        Arc::new(move |args| {
            let [prefix] = args else { return Vec::new() };
            let Some(source) = source.upgrade() else {
                return Vec::new();
            };
            source.complete(prefix)
        })
    }
}

impl Drop for EditPromptCompletion {
    fn drop(&mut self) {
        if let Some(source) = self.source.take() {
            *source.menu.lock().expect("edit-prompt menu") = Menu::default();
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Source {
    /// Returns prefix matches for this editor generation, or requests a load.
    fn complete(&self, prefix: &str) -> Vec<CompletionItem> {
        let Some(agent_id) = self.routing.selected_agent_id() else {
            return Vec::new();
        };
        if self.routing.agent_is_ephemeral(&agent_id) {
            return Vec::new();
        }
        let request = Request {
            agent_id,
            generation: self.term.completion_refresh_generation(),
        };
        let mut menu = self.menu.lock().expect("edit-prompt menu");
        if menu.request.as_ref() != Some(&request) {
            *menu = Menu {
                request: Some(request),
                items: None,
            };
            let _ = self.wake.try_send(());
        }
        menu.items
            .iter()
            .flatten()
            .enumerate()
            .filter(|(index, item)| {
                item.value.starts_with(prefix) || index.to_string().starts_with(prefix)
            })
            .map(|(_, item)| item)
            .cloned()
            .collect()
    }
}

/// Refreshes the active menu when the checkpoint changes, never reading live
/// journal bytes past the validated boundary or disturbing a previewed row.
fn load_previews(
    agents_dir: &Path,
    term: &TermHandle,
    menu: &Mutex<Menu>,
    wake: mpsc::Receiver<()>,
) {
    let mut loaded = None;
    loop {
        let wake = if loaded.is_some() {
            wake.recv_timeout(CHECKPOINT_POLL_INTERVAL)
        } else {
            wake.recv()
                .map_err(|_| mpsc::RecvTimeoutError::Disconnected)
        };
        if wake == Err(mpsc::RecvTimeoutError::Disconnected) {
            break;
        }
        let request = menu.lock().expect("edit-prompt menu").request.clone();
        let generation = term.completion_refresh_generation();
        let Some(request) = request.filter(|request| request.generation == generation) else {
            loaded = None;
            continue;
        };
        let checkpoint = tau_session_inspect::chat_checkpoint_hint(agents_dir, &request.agent_id);
        if loaded
            .as_ref()
            .is_some_and(|(previous, hint)| previous == &request && hint == &checkpoint)
        {
            continue;
        }
        let items = tau_session_inspect::load_agent_responses(agents_dir, &request.agent_id)
            .map_or_else(|_| Vec::new(), |replies| completion_items(&replies));
        let mut menu = menu.lock().expect("edit-prompt menu");
        if menu.request.as_ref() == Some(&request) {
            menu.items = Some(items);
            drop(menu);
            term.request_completion_refresh_if_generation(request.generation);
        }
        loaded = Some((request, checkpoint));
    }
}

/// Builds one inline preview per response without changing the editor's text.
fn completion_items(replies: &AgentResponses) -> Vec<CompletionItem> {
    let agent_label = truncate_to_width(replies.agent_id.as_str(), MAX_AGENT_LABEL_WIDTH);
    replies
        .newest_first()
        .map(|(seq, response)| {
            let response = response.trim_start();
            let end = response.floor_char_boundary(MAX_PREVIEW_BYTES);
            let mut preview = response[..end]
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            if end < response.len() {
                preview.push('…');
            }
            CompletionItem::new(format!("{}/{seq}", replies.agent_id), preview)
                .with_label(format!("{agent_label}/{seq}"))
        })
        .collect()
}
