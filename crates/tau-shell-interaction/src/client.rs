//! Transport-independent UI endpoint state and authenticated reply validation.

use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use tau_proto::{EventDelivery, EventPublisher};

use super::*;

/// One authenticated, currently advertised shell-like process.
#[derive(Clone, Debug)]
pub struct Endpoint {
    /// Explicit command/completion recipient.
    pub target: Target,
    /// Immutable generic publisher metadata expected on every reply.
    pub publisher: EventPublisher,
    /// This process accepts shell execution.
    pub execute: bool,
    /// This process performs path enumeration.
    pub complete: bool,
}

/// A validated local execution intent. Resolving a future agent must not
/// silently retarget the command if the selected shell process restarts.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PreparedExecution {
    /// Attachment session in which this process advertised.
    session_id: SessionId,
    /// Exact selected endpoint process and authenticated connection.
    target: Target,
    /// Publisher generation paired with the advertised nonce.
    publisher: EventPublisher,
    /// Original bounded invocation for rendering and draft recovery.
    line: String,
    /// Byte offset of its literal command, after the instance selector.
    command_start: usize,
    /// Whether this invocation addresses the agent as well as the UI.
    include_in_context: bool,
}

impl PreparedExecution {
    /// Return the submitted command line for attachment-local recovery.
    pub fn line(&self) -> &str {
        &self.line
    }

    /// Whether execution requires a resolved agent recipient.
    pub fn includes_agent_context(&self) -> bool {
        self.include_in_context
    }
}

/// Validated observations for the UI's renderer and asynchronous completion
/// cache.
#[derive(Default)]
pub struct ClientUpdate {
    /// An authenticated endpoint was added, replaced, or removed.
    pub changed_endpoint: Option<ExtensionName>,
    /// This live passive append is already represented by a validated terminal
    /// card. Historical generic append facts are never suppressed.
    pub suppress_event: bool,
    /// Presentation-only legacy DTO projections; never publish them to the
    /// harness.
    pub events: Vec<Event>,
    /// New discovery/running queries, never automatic execution retries.
    pub requests: Vec<Request>,
    /// Correlated token-completion responses; the caller still checks draft
    /// state.
    pub completions: Vec<(Context, Target, Vec<PathCandidate>)>,
    /// User-facing diagnostics, including distinct passive append failure.
    pub diagnostics: Vec<String>,
}

/// Immutable command ownership plus local terminal deduplication.
struct TrackedCommand {
    /// Exact process that accepted or was explicitly selected for this command.
    endpoint: Endpoint,
    /// Original command before instance-labelled display projection.
    command: UiShellCommand,
    /// Submitted selector and spacing, or the canonical spelling for observers.
    invocation_prefix: String,
    /// Whether this UI has observed extension acceptance.
    accepted: bool,
    /// Whether a terminal or unconfirmed-outcome notice was already shown.
    terminal: bool,
    /// A real endpoint result, unlike a local disconnect/rejection, was
    /// rendered.
    finished_observed: bool,
    /// Whether silence was already reported while allowing a late real result.
    acceptance_notified: bool,
    /// Time after which silence must be shown as unconfirmed, never as
    /// nonexecution.
    acceptance_deadline: Instant,
}

/// UI-owned shell inventory, correlations, and terminal deduplication.
pub struct Client {
    /// One immutable harness session for this attachment.
    session_id: SessionId,
    /// Latest bounded discovery round and its response deadline.
    discovery: Option<(String, Instant)>,
    /// Latest lifecycle observation per configured name.
    lifecycle: HashMap<ExtensionName, (tau_proto::ExtensionInstanceId, bool)>,
    /// Advertisements authenticated by generic publisher metadata.
    endpoints: BTreeMap<ExtensionName, Endpoint>,
    /// Local pending and observed operations. Tombstones prevent duplicate
    /// display.
    commands: HashMap<String, TrackedCommand>,
    /// Outstanding running-state queries for newly discovered incarnations.
    running_queries: HashMap<String, Target>,
}

impl Client {
    /// Create an empty attachment-local inventory. Discovery is explicit.
    pub fn new(session_id: SessionId) -> Self {
        Self {
            session_id,
            discovery: None,
            lifecycle: HashMap::new(),
            endpoints: BTreeMap::new(),
            commands: HashMap::new(),
            running_queries: HashMap::new(),
        }
    }

    /// Query after subscribing, and again after lifecycle readiness changes.
    pub fn discover(&mut self) -> Request {
        let request = Request {
            context: self.context(None),
            target: None,
            operation: Operation::Discover,
        };
        self.discovery = Some((
            request.context.request_id.clone(),
            Instant::now() + Duration::from_secs(5),
        ));
        request
    }

    /// Return the current explicitly named capabilities.
    pub fn endpoints(&self) -> impl Iterator<Item = &Endpoint> {
        self.endpoints.values()
    }

    /// Create a fresh correlation without transmitting a prompt draft.
    pub fn context(&self, agent_id: Option<AgentId>) -> Context {
        Context {
            session_id: self.session_id.clone(),
            agent_id,
            request_id: nonce(),
        }
    }

    /// Resolve mandatory syntax once and register pending ownership before
    /// send.
    pub fn execute(&mut self, line: &str, agent_id: Option<AgentId>) -> Result<Request, String> {
        self.start_execution(self.prepare_execution(line)?, agent_id)
    }

    /// Resolve syntax and executor identity without starting or registering a
    /// command.
    pub fn prepare_execution(&self, line: &str) -> Result<PreparedExecution, String> {
        let (instance, command, include_in_context) = parse_command(line).map_err(str::to_owned)?;
        let endpoint = self
            .endpoints
            .get(&instance)
            .filter(|endpoint| endpoint.execute)
            .ok_or_else(|| {
                format!(
                    "shell instance `{instance}` is unavailable; no default executor is selected"
                )
            })?;
        self.check_execution_capacity()?;
        // Keep even an unusually padded selector bounded, like ordinary
        // invocation display.
        let prefix = &line[..line.len() - command.len()];
        let prefix = if prefix.len() <= COMMAND_LIMIT {
            prefix.to_owned()
        } else {
            invocation_prefix(endpoint, include_in_context)
        };
        Ok(PreparedExecution {
            session_id: self.session_id.clone(),
            target: endpoint.target.clone(),
            publisher: endpoint.publisher.clone(),
            command_start: prefix.len(),
            line: prefix + command,
            include_in_context,
        })
    }

    fn check_execution_capacity(&self) -> Result<(), String> {
        if self.commands.len() >= OPERATION_LIMIT {
            return Err("this UI's shell-operation capacity is exhausted; reattach to start a fresh observation window".to_owned());
        }
        Ok(())
    }

    /// Bind a prepared invocation to its resolved recipient and register it
    /// once before send.
    pub fn start_execution(
        &mut self,
        prepared: PreparedExecution,
        agent_id: Option<AgentId>,
    ) -> Result<Request, String> {
        let PreparedExecution {
            session_id,
            target,
            publisher,
            line,
            command_start,
            include_in_context,
        } = prepared;
        let endpoint = self
            .endpoints
            .get(&target.instance)
            .filter(|ep| {
                session_id == self.session_id
                    && ep.execute
                    && ep.target == target
                    && ep.publisher == publisher
            })
            .cloned()
            .ok_or_else(|| {
                "the selected shell instance changed; command was not sent".to_owned()
            })?;
        let (prefix, command) = line.split_at(command_start);
        if include_in_context && agent_id.is_none() {
            return Err(
                "!! requires a selected loaded agent; use !instance command for UI-only output"
                    .to_owned(),
            );
        }
        self.check_execution_capacity()?;
        let context = self.context(agent_id);
        let request = Request {
            context: context.clone(),
            target: Some(endpoint.target.clone()),
            operation: Operation::Execute {
                command: command.to_owned(),
                include_in_context,
            },
        };
        self.commands.insert(
            context.request_id.clone(),
            TrackedCommand {
                invocation_prefix: prefix.to_owned(),
                endpoint,
                command: UiShellCommand {
                    session_id: context.session_id,
                    command_id: context.request_id.parse().expect("nonce is a command ID"),
                    command: command.to_owned(),
                    include_in_context,
                    target_agent_id: context.agent_id,
                },
                accepted: false,
                terminal: false,
                finished_observed: false,
                acceptance_notified: false,
                acceptance_deadline: Instant::now() + Duration::from_secs(5),
            },
        );
        Ok(request)
    }

    /// Request cancellation of this UI's known active work for an agent.
    /// The executor independently checks the original connection owner.
    pub fn cancel(&self, agent_id: Option<&AgentId>) -> Vec<Request> {
        self.commands
            .iter()
            .filter(|(_, command)| {
                !command.terminal && command.command.target_agent_id.as_ref() == agent_id
            })
            .map(|(id, command)| Request {
                context: self.context(command.command.target_agent_id.clone()),
                target: Some(command.endpoint.target.clone()),
                operation: Operation::Cancel {
                    command_id: id.clone(),
                },
            })
            .collect()
    }

    /// Whether a registered execution is still awaiting a definitive endpoint
    /// outcome. Missing acceptance alone does not settle an execution.
    pub fn execution_pending(&self, request_id: &str) -> bool {
        self.commands
            .get(request_id)
            .is_some_and(|command| !command.terminal)
    }

    /// Mark timed-out acceptance as unconfirmed without retrying execution.
    pub fn tick(&mut self) -> ClientUpdate {
        self.tick_at(Instant::now())
    }

    /// Evaluate all acceptance deadlines against a single clock reading.
    pub(crate) fn tick_at(&mut self, now: Instant) -> ClientUpdate {
        let mut update = ClientUpdate::default();
        for command in self.commands.values_mut() {
            if !command.accepted
                && !command.terminal
                && !command.acceptance_notified
                && now >= command.acceptance_deadline
            {
                command.acceptance_notified = true;
                update.diagnostics.push(format!(
                    "{}: command outcome unconfirmed (no acceptance); execution was not retried",
                    command.endpoint.target.instance,
                ));
            }
        }
        update
    }

    /// Fold authenticated lifecycle and custom replies. Historical custom
    /// frames never restore execution or command ownership.
    pub fn observe(&mut self, delivery: &EventDelivery) -> ClientUpdate {
        self.observe_parts(
            &delivery.event,
            delivery.publisher.as_ref(),
            delivery.replay,
        )
    }

    /// Correlate a passive append with the shell process and agent that own it.
    fn passive_command(
        &self,
        operation_id: &str,
        publisher: &ExtensionName,
        agent_id: &AgentId,
    ) -> Option<&TrackedCommand> {
        let (nonce, command_id) = operation_id.split_once(':')?;
        self.commands.get(command_id).filter(|command| {
            command.endpoint.target.nonce == nonce
                && &command.endpoint.target.instance == publisher
                && command.command.target_agent_id.as_ref() == Some(agent_id)
        })
    }

    /// Observe a borrowed delivery without copying its potentially large
    /// payload.
    pub fn observe_parts(
        &mut self,
        event: &Event,
        publisher: Option<&EventPublisher>,
        replay: bool,
    ) -> ClientUpdate {
        let mut update = ClientUpdate::default();
        match event {
            Event::AgentPassiveContextAppended(appended)
                if !replay
                    && publisher == Some(&EventPublisher::Harness)
                    && appended.session_id == self.session_id =>
            {
                update.suppress_event = self
                    .passive_command(
                        &appended.operation_id,
                        &appended.publisher,
                        &appended.agent_id,
                    )
                    .is_some_and(|command| command.finished_observed);
            }
            Event::ExtensionReady(ready) => {
                self.lifecycle
                    .insert(ready.extension_name.clone(), (ready.instance_id, true));
                if !replay {
                    update.requests.push(self.discover());
                }
            }
            Event::ExtensionExited(exited) => {
                self.lifecycle
                    .insert(exited.extension_name.clone(), (exited.instance_id, false));
                self.retire(&exited.extension_name, &mut update);
            }
            Event::ExtPassiveContextAppendResult(result)
                if !replay
                    && publisher == Some(&EventPublisher::Harness)
                    && result.session_id == self.session_id =>
            {
                if let tau_proto::PassiveContextAppendOutcome::Failed { reason } = &result.outcome
                    && self
                        .passive_command(&result.operation_id, &result.publisher, &result.agent_id)
                        .is_some()
                {
                    update.diagnostics.push(format!(
                        "{}: command completed; context insertion failed: {reason}",
                        result.publisher,
                    ));
                }
            }
            _ => {}
        }
        if replay {
            return update;
        }
        let Some(reply) = decode_reply(event) else {
            return update;
        };
        if reply.context.session_id != self.session_id {
            return update;
        }
        let Some(
            publisher @ EventPublisher::Extension {
                name, instance_id, ..
            },
        ) = publisher
        else {
            return update;
        };
        if name != &reply.target.instance
            || reply.target.nonce.len() != 32
            || !reply
                .target
                .nonce
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit())
            || self
                .lifecycle
                .get(name)
                .is_some_and(|(id, live)| id != instance_id || !live)
        {
            return update;
        }
        if let Response::Available { execute, complete } = reply.response {
            if !self.discovery.as_ref().is_some_and(|(id, deadline)| {
                id == &reply.context.request_id && Instant::now() < *deadline
            }) {
                return update;
            }
            let unchanged = self
                .endpoints
                .get(name)
                .is_some_and(|known| known.target == reply.target && known.publisher == *publisher);
            if unchanged {
                return update;
            }
            let changed = self
                .endpoints
                .get(name)
                .is_some_and(|known| known.target != reply.target || known.publisher != *publisher);
            if changed {
                self.retire(name, &mut update);
            }
            update.changed_endpoint = Some(name.clone());
            self.endpoints.insert(
                name.clone(),
                Endpoint {
                    target: reply.target.clone(),
                    publisher: publisher.clone(),
                    execute,
                    complete,
                },
            );
            let query = Request {
                context: self.context(None),
                target: Some(reply.target),
                operation: Operation::Running,
            };
            self.running_queries.insert(
                query.context.request_id.clone(),
                query.target.clone().expect("running query target"),
            );
            update.requests.push(query);
            return update;
        }
        let Some(endpoint) = self
            .endpoints
            .get(name)
            .filter(|known| known.target == reply.target && known.publisher == *publisher)
            .cloned()
        else {
            return update;
        };
        match reply.response {
            Response::Started(started) => {
                if command_context_matches(&started.command, &reply.context) {
                    self.accept_started(&endpoint, started.command, &mut update);
                }
            }
            Response::Running { command }
                if self.running_queries.get(&reply.context.request_id) == Some(&reply.target)
                    && command.command.session_id == reply.context.session_id
                    && command.command.target_agent_id == reply.context.agent_id =>
            {
                self.accept_started(&endpoint, command.command, &mut update);
            }
            Response::RunningComplete if reply.context.agent_id.is_none() => {
                if self.running_queries.get(&reply.context.request_id) == Some(&reply.target) {
                    self.running_queries.remove(&reply.context.request_id);
                }
            }
            Response::Progress(progress) => {
                if let Some(command) = self.commands.get(progress.command_id.as_str())
                    && command.accepted
                    && !command.terminal
                    && command.endpoint.target == reply.target
                    && command_context_matches(&command.command, &reply.context)
                    && progress.target_agent_id == command.command.target_agent_id
                    && progress.chunk.len() <= 16 * 1024
                {
                    update.events.push(Event::ShellCommandProgress(progress));
                }
            }
            Response::Finished(mut finished) => {
                if let Some(command) = self.commands.get_mut(finished.command_id.as_str())
                    && !command.terminal
                    && command.endpoint.target == reply.target
                    && command_context_matches(&command.command, &reply.context)
                    && finished.session_id == command.command.session_id
                    && finished.target_agent_id == command.command.target_agent_id
                    && finished.command == command.command.command
                    && finished.include_in_context == command.command.include_in_context
                    && finished.output.len() <= 64 * 1024
                {
                    if !command.accepted {
                        update.events.push(command.display_start());
                    }
                    command.terminal = true;
                    command.finished_observed = true;
                    finished.command = command.display_invocation();
                    update.events.push(Event::ShellCommandFinished(finished));
                }
            }
            Response::Rejected { reason } => {
                if let Some(command) = self.commands.get_mut(&reply.context.request_id)
                    && !command.accepted
                    && !command.terminal
                    && command.endpoint.target == reply.target
                    && command_context_matches(&command.command, &reply.context)
                {
                    command.terminal = true;
                    update.diagnostics.push(format!(
                        "{}: {}",
                        reply.target.instance,
                        reason.chars().take(512).collect::<String>()
                    ));
                }
            }
            Response::Completed { candidates }
                if candidates.len() <= COMPLETION_LIMIT
                    && candidates.iter().all(|candidate| {
                        candidate.value.len() <= TOKEN_LIMIT
                            && !candidate.value.chars().any(char::is_control)
                    }) =>
            {
                update
                    .completions
                    .push((reply.context, reply.target, candidates));
            }
            _ => {}
        }
        update
    }

    fn accept_started(
        &mut self,
        endpoint: &Endpoint,
        command: UiShellCommand,
        update: &mut ClientUpdate,
    ) {
        if command.command.is_empty() || command.command.len() > COMMAND_LIMIT {
            return;
        }
        if !self.commands.contains_key(command.command_id.as_str()) {
            if self.commands.len() >= OPERATION_LIMIT {
                return;
            }
            self.commands.insert(
                command.command_id.to_string(),
                TrackedCommand {
                    invocation_prefix: invocation_prefix(endpoint, command.include_in_context),
                    endpoint: endpoint.clone(),
                    command: command.clone(),
                    accepted: false,
                    terminal: false,
                    finished_observed: false,
                    acceptance_notified: false,
                    acceptance_deadline: Instant::now() + Duration::from_secs(5),
                },
            );
        }
        let known = self
            .commands
            .get_mut(command.command_id.as_str())
            .expect("command inserted");
        if known.command == command
            && known.endpoint.target == endpoint.target
            && !known.accepted
            && !known.terminal
        {
            known.accepted = true;
            update.events.push(known.display_start());
        }
    }

    fn retire(&mut self, name: &ExtensionName, update: &mut ClientUpdate) {
        if self.endpoints.remove(name).is_some() {
            update.changed_endpoint = Some(name.clone());
        }
        self.running_queries
            .retain(|_, target| &target.instance != name);
        for command in self.commands.values_mut() {
            if &command.endpoint.target.instance == name && !command.terminal {
                command.terminal = true;
                update.diagnostics.push(format!(
                    "{name}: command disconnected; outcome unknown, execution was not retried"
                ));
                if command.accepted {
                    update.events.push(Event::ShellCommandFinished(ShellCommandFinished {
                        session_id: command.command.session_id.clone(),
                        command_id: command.command.command_id.clone(),
                        target_agent_id: command.command.target_agent_id.clone(),
                         command: command.display_invocation(),
                        include_in_context: command.command.include_in_context,
                        output: "Executor disconnected. Execution outcome unknown; the command was not retried.".to_owned(),
                        exit_code: None,
                        cancelled: false,
                    }));
                }
            }
        }
    }
}

fn command_context_matches(command: &UiShellCommand, context: &Context) -> bool {
    command.command_id.as_str() == context.request_id
        && command.session_id == context.session_id
        && command.target_agent_id == context.agent_id
}

fn invocation_prefix(endpoint: &Endpoint, include_in_context: bool) -> String {
    let bang = if include_in_context { "!!" } else { "!" };
    format!("{bang}{} ", endpoint.target.instance)
}

impl TrackedCommand {
    fn display_invocation(&self) -> String {
        format!("{}{}", self.invocation_prefix, self.command.command)
    }

    fn display_start(&self) -> Event {
        let mut command = self.command.clone();
        command.command = self.display_invocation();
        Event::UiShellCommand(command)
    }
}
