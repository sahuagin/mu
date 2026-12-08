//! Tests for the queue-driven agent loop. MockProvider and MockTool
//! let tests script LLM and tool behavior precisely without spawning
//! real LLM calls or running real tools.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::stream::{self, BoxStream};
use futures::StreamExt as _;
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;

use super::*;
use crate::agent::provider::{MessageInput, Provider, ProviderError, ProviderEvent};
use crate::agent::tool::{Tool, ToolResult, ToolSpec};
use crate::agent::types::{AgentMessage, AssistantMessage, ContentBlock, StopReason, ToolCall};
use crate::context::ProviderRole;

/// Test shim: build [`SpawnArgs`] from positional args so the existing call
/// sites convert with a single rename. Test-only ergonomics; production uses
/// the struct directly, so the lint allow lives here, on test code.
#[allow(clippy::too_many_arguments)]
fn loop_with(
    provider: Arc<dyn Provider>,
    provider_kind: Arc<str>,
    model: Arc<str>,
    tools: Vec<Arc<dyn Tool>>,
    config: AgentConfig,
    events: mpsc::Sender<AgentEvent>,
    pending_approvals: PendingApprovals,
    capability: SessionCapability,
) -> AgentLoop {
    AgentLoop::spawn(SpawnArgs {
        provider,
        provider_kind,
        model,
        tools,
        config,
        events,
        pending_approvals,
        capability,
        live_context_soft_limit: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
    })
}

// ============================================================================
// MockProvider
// ============================================================================

enum MockResponse {
    Events(Vec<ProviderEvent>),
    /// Provider::stream fails before returning a stream. Used for retry
    /// tests; mid-stream ProviderEvent::Error is a different boundary.
    StartError(String),
    /// mu-049: `Provider::stream` fails with the typed usage cap (the 429
    /// body before any stream) — a rejection, not an accepted request.
    StartUsageLimit(crate::agent::UsageLimit),
    /// Events released only after the paired gate fires. Lets a test
    /// hold a stream open while it injects input (which lands in
    /// handle_invoke_llm's `buffered`), then complete the stream
    /// deterministically (mu-wf5w).
    GatedEvents(Vec<ProviderEvent>, oneshot::Receiver<()>),
    /// Stream that never produces events. Used to simulate a long-
    /// running provider call for cancel and queue-ordering tests.
    Pending,
    /// mu-197pd: yields the events, then hangs forever — a peer that
    /// died mid-stream without closing the connection.
    EventsThenPending(Vec<ProviderEvent>),
}

struct MockProvider {
    responses: Mutex<VecDeque<MockResponse>>,
    /// mu-z0jb: advertise ProviderCapabilities::truncates_over_window_prompts
    /// so tests can exercise the capability-driven pre-dispatch refusal.
    truncates_over_window: bool,
    /// mu-frvot: what each `stream` call was given — the system prompt and
    /// the number of tools — so a test can assert what the model was TOLD
    /// on a given turn, not only what it answered. Shared out through
    /// [`MockProvider::calls_handle`] before the mock is moved into the loop.
    calls: Arc<Mutex<Vec<SeenCall>>>,
}

/// mu-frvot: one recorded `Provider::stream` request.
#[derive(Debug, Clone)]
struct SeenCall {
    system_prompt: Option<String>,
    tool_count: usize,
    /// Every system-role message in the projected input, in order — the
    /// channel a real provider renders, which the `system_prompt` argument
    /// is not (projected providers ignore it).
    projected_system: Vec<String>,
    /// The last projected message: role, content, and the span ids behind it.
    last_message: Option<(ProviderRole, String, Vec<String>)>,
}

impl MockProvider {
    /// mu-frvot: a handle onto the recorded requests, valid after the mock
    /// has been moved into `spawn_loop`.
    fn calls_handle(&self) -> Arc<Mutex<Vec<SeenCall>>> {
        Arc::clone(&self.calls)
    }

    fn new(responses: Vec<Vec<ProviderEvent>>) -> Self {
        Self {
            responses: Mutex::new(responses.into_iter().map(MockResponse::Events).collect()),
            truncates_over_window: false,
            calls: Default::default(),
        }
    }

    /// mu-z0jb: mark this mock as a fail-open (silently truncating)
    /// provider so the loop's over-window refusal fires for it.
    fn truncating_over_window(mut self) -> Self {
        self.truncates_over_window = true;
        self
    }

    fn pending() -> Self {
        let mut q = VecDeque::new();
        q.push_back(MockResponse::Pending);
        Self {
            responses: Mutex::new(q),
            truncates_over_window: false,
            calls: Default::default(),
        }
    }

    /// mu-197pd: n consecutive streams that never yield — the shape of
    /// a peer that died without FIN/RST, once per retry attempt.
    fn pending_times(n: usize) -> Self {
        let mut q = VecDeque::new();
        for _ in 0..n {
            q.push_back(MockResponse::Pending);
        }
        Self {
            responses: Mutex::new(q),
            truncates_over_window: false,
            calls: Default::default(),
        }
    }

    /// mu-197pd: a stream that yields `events` then hangs forever —
    /// the peer died mid-stream.
    fn events_then_hang(events: Vec<ProviderEvent>) -> Self {
        let mut q = VecDeque::new();
        q.push_back(MockResponse::EventsThenPending(events));
        Self {
            responses: Mutex::new(q),
            truncates_over_window: false,
            calls: Default::default(),
        }
    }

    /// mu-049: the first request is rejected with the typed usage cap;
    /// nothing follows (a fallback route answers, or nothing does).
    fn start_usage_limit(limit: crate::agent::UsageLimit) -> Self {
        let mut q = VecDeque::new();
        q.push_back(MockResponse::StartUsageLimit(limit));
        Self {
            responses: Mutex::new(q),
            truncates_over_window: false,
            calls: Default::default(),
        }
    }

    fn start_error_then(events: Vec<ProviderEvent>) -> Self {
        let mut q = VecDeque::new();
        q.push_back(MockResponse::StartError(
            "anthropic request: error sending request for url (https://api.anthropic.com/v1/messages)".into(),
        ));
        q.push_back(MockResponse::Events(events));
        Self {
            responses: Mutex::new(q),
            truncates_over_window: false,
            calls: Default::default(),
        }
    }

    /// First response is gated on the returned sender; subsequent
    /// responses stream immediately. Used to hold an ask's final
    /// stream open while the test races a follow-up input in (mu-wf5w).
    fn gated_first(
        first: Vec<ProviderEvent>,
        rest: Vec<Vec<ProviderEvent>>,
    ) -> (Self, oneshot::Sender<()>) {
        let (gate_tx, gate_rx) = oneshot::channel();
        let mut q = VecDeque::new();
        q.push_back(MockResponse::GatedEvents(first, gate_rx));
        for events in rest {
            q.push_back(MockResponse::Events(events));
        }
        (
            Self {
                responses: Mutex::new(q),
                truncates_over_window: false,
                calls: Default::default(),
            },
            gate_tx,
        )
    }

    /// MockProvider that returns the same response repeatedly. Used
    /// for the iteration-cap test where we don't know how many times
    /// the loop will call us.
    fn forever(events: Vec<ProviderEvent>) -> Self {
        let mut q = VecDeque::new();
        for _ in 0..100 {
            q.push_back(MockResponse::Events(events.clone()));
        }
        Self {
            responses: Mutex::new(q),
            truncates_over_window: false,
            calls: Default::default(),
        }
    }
}

#[async_trait]
impl Provider for MockProvider {
    fn capabilities(&self) -> crate::agent::capabilities::ProviderCapabilities {
        crate::agent::capabilities::ProviderCapabilities {
            truncates_over_window_prompts: self.truncates_over_window,
            ..Default::default()
        }
    }

    async fn stream(
        &self,
        system_prompt: Option<&str>,
        _effort: Option<&str>,
        _input: MessageInput<'_>,
        tools: &[ToolSpec],
        _cancel_rx: oneshot::Receiver<()>,
    ) -> Result<BoxStream<'static, ProviderEvent>, ProviderError> {
        let (projected_system, last_message) = match &_input {
            MessageInput::Projected(pmsgs) => (
                pmsgs
                    .messages
                    .iter()
                    .filter(|m| m.role() == ProviderRole::System)
                    .map(|m| m.content().to_owned())
                    .collect(),
                pmsgs.messages.last().map(|m| {
                    (
                        m.role(),
                        m.content().to_owned(),
                        m.source_span_ids()
                            .iter()
                            .map(|id| id.to_string())
                            .collect(),
                    )
                }),
            ),
            MessageInput::Legacy(_) => (Vec::new(), None),
        };
        self.calls.lock().expect("mutex poisoned").push(SeenCall {
            system_prompt: system_prompt.map(str::to_owned),
            tool_count: tools.len(),
            projected_system,
            last_message,
        });
        let chunk = self.responses.lock().expect("mutex poisoned").pop_front();
        match chunk {
            Some(MockResponse::Events(events)) => Ok(Box::pin(stream::iter(events))),
            Some(MockResponse::StartError(message)) => Err(ProviderError::Other(message)),
            Some(MockResponse::StartUsageLimit(limit)) => Err(ProviderError::UsageLimit(limit)),
            Some(MockResponse::GatedEvents(events, gate)) => Ok(Box::pin(
                stream::once(async move {
                    let _ = gate.await;
                    stream::iter(events)
                })
                .flatten(),
            )),
            Some(MockResponse::Pending) => Ok(Box::pin(stream::pending())),
            Some(MockResponse::EventsThenPending(events)) => {
                Ok(Box::pin(stream::iter(events).chain(stream::pending())))
            }
            None => Ok(Box::pin(stream::iter(Vec::<ProviderEvent>::new()))),
        }
    }
}

// ============================================================================
// MockTool
// ============================================================================

struct MockTool {
    name: String,
    /// FIFO queue of (delay, result) pairs. Each execute() call pops one.
    /// If the queue is empty, returns a default error.
    responses: Mutex<VecDeque<(Duration, ToolResult)>>,
    /// Optional non-default policy. Tests use `with_policy(...)` to
    /// mark a mock as needing approval (PermissionLevel::Ask), etc.
    policy_override: Option<crate::agent::tool::ToolPolicy>,
    /// mu-bkjr: when Some, `Tool::validate` returns `Err(reason)` for
    /// every call regardless of arguments. Used to test that the
    /// dispatcher's pre-flight gate short-circuits without firing
    /// the approval round-trip.
    validate_rejection: Option<String>,
    /// mu-2e0h: when true the spec declares verbatim_result, so the
    /// tier-1 ingestion filter must bypass this tool's output.
    verbatim_result: bool,
    /// mu-09z5y: what `Tool::working_dir` reports (None = default).
    working_dir: Option<std::path::PathBuf>,
}

impl MockTool {
    fn ok(name: &str, content: &str) -> Self {
        let mut q = VecDeque::new();
        q.push_back((
            Duration::from_millis(0),
            ToolResult {
                content: content.to_owned(),
                is_error: false,
            },
        ));
        Self {
            name: name.to_owned(),
            responses: Mutex::new(q),
            policy_override: None,
            validate_rejection: None,
            verbatim_result: false,
            working_dir: None,
        }
    }

    fn err(name: &str, content: &str) -> Self {
        let mut q = VecDeque::new();
        q.push_back((
            Duration::from_millis(0),
            ToolResult {
                content: content.to_owned(),
                is_error: true,
            },
        ));
        Self {
            name: name.to_owned(),
            responses: Mutex::new(q),
            policy_override: None,
            validate_rejection: None,
            verbatim_result: false,
            working_dir: None,
        }
    }

    fn always_ok(name: &str, content: &str) -> Self {
        let mut q = VecDeque::new();
        for _ in 0..100 {
            q.push_back((
                Duration::from_millis(0),
                ToolResult {
                    content: content.to_owned(),
                    is_error: false,
                },
            ));
        }
        Self {
            name: name.to_owned(),
            responses: Mutex::new(q),
            policy_override: None,
            validate_rejection: None,
            verbatim_result: false,
            working_dir: None,
        }
    }

    /// Set a non-default policy on this MockTool. Used by mu-029
    /// tests to mark a mock as PermissionLevel::Ask, etc.
    fn with_policy(mut self, policy: crate::agent::tool::ToolPolicy) -> Self {
        self.policy_override = Some(policy);
        self
    }

    /// mu-bkjr: configure `Tool::validate` to reject every call with
    /// this reason. The dispatcher should short-circuit the call
    /// before any approval round-trip is dispatched.
    fn with_validate_rejection(mut self, reason: impl Into<String>) -> Self {
        self.validate_rejection = Some(reason.into());
        self
    }

    /// mu-2e0h: declare verbatim_result in the spec so the tier-1
    /// ingestion filter bypasses this tool's output.
    fn with_verbatim_result(mut self) -> Self {
        self.verbatim_result = true;
        self
    }

    /// mu-09z5y: report this directory from `Tool::working_dir`.
    fn with_working_dir(mut self, dir: &str) -> Self {
        self.working_dir = Some(dir.into());
        self
    }

    fn delayed(name: &str, content: &str, delay: Duration) -> Self {
        let mut q = VecDeque::new();
        q.push_back((
            delay,
            ToolResult {
                content: content.to_owned(),
                is_error: false,
            },
        ));
        Self {
            name: name.to_owned(),
            responses: Mutex::new(q),
            policy_override: None,
            validate_rejection: None,
            verbatim_result: false,
            working_dir: None,
        }
    }
}

#[async_trait]
impl Tool for MockTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.clone(),
            description: format!("Mock tool: {}", self.name),
            input_schema: json!({"type": "object"}),
            // mu-cvm5: the production default now FAILS CLOSED (Mutating +
            // Ask). These mocks model "a benign tool that just runs" unless
            // a test explicitly sets a stricter policy via with_policy(),
            // so they default to the read_only() opt-in — preserving the
            // pre-flip test intent (no spurious Ask gate / refusal).
            policy: self
                .policy_override
                .clone()
                .unwrap_or_else(crate::agent::tool::ToolPolicy::read_only),
            verbatim_result: self.verbatim_result,
            ..Default::default()
        }
    }

    fn validate(&self, _arguments: &Value) -> Result<(), String> {
        match &self.validate_rejection {
            Some(reason) => Err(reason.clone()),
            None => Ok(()),
        }
    }

    fn working_dir(&self) -> Option<std::path::PathBuf> {
        self.working_dir.clone()
    }

    async fn execute(&self, _arguments: Value, _cancel_rx: oneshot::Receiver<()>) -> ToolResult {
        let entry = self.responses.lock().expect("mutex poisoned").pop_front();
        let (delay, result) = entry.unwrap_or_else(|| {
            (
                Duration::from_millis(0),
                ToolResult {
                    content: "no response queued".to_owned(),
                    is_error: true,
                },
            )
        });
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        result
    }
}

// ============================================================================
// Helpers
// ============================================================================

fn user_msg(content: &str) -> AgentMessage {
    AgentMessage::User {
        content: content.to_owned(),
    }
}

fn assistant_text(text: &str) -> AssistantMessage {
    AssistantMessage {
        content: vec![ContentBlock::Text { text: text.into() }],
        stop_reason: StopReason::EndTurn,
        usage: None,
    }
}

fn assistant_tool_call(id: &str, name: &str, args: Value) -> AssistantMessage {
    use crate::agent::ToolArgs;
    AssistantMessage {
        content: vec![ContentBlock::ToolCall(ToolCall {
            id: id.to_owned(),
            name: name.to_owned(),
            arguments: ToolArgs::new(args).unwrap(),
        })],
        stop_reason: StopReason::ToolUse,
        usage: None,
    }
}

fn spawn_loop(
    provider: MockProvider,
    tools: Vec<MockTool>,
    config: AgentConfig,
) -> (AgentLoop, mpsc::Receiver<AgentEvent>) {
    let (events_tx, events_rx) = mpsc::channel(64);
    let provider: Arc<dyn Provider> = Arc::new(provider);
    let tools: Vec<Arc<dyn Tool>> = tools
        .into_iter()
        .map(|t| Arc::new(t) as Arc<dyn Tool>)
        .collect();
    let approvals: PendingApprovals = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let capability: SessionCapability = Arc::new(Mutex::new(crate::capability::Capability::root()));
    let loop_ = loop_with(
        provider,
        Arc::from("faux"),
        Arc::from("faux"),
        tools,
        config,
        events_tx,
        approvals,
        capability,
    );
    (loop_, events_rx)
}

async fn collect_events(mut rx: mpsc::Receiver<AgentEvent>) -> Vec<AgentEvent> {
    let mut events = Vec::new();
    while let Some(e) = rx.recv().await {
        events.push(e);
    }
    events
}

/// Match an event against a "kind" pattern. Used to assert ordering
/// without inspecting full payloads.
fn kind(event: &AgentEvent) -> &'static str {
    match event {
        AgentEvent::AgentStart => "agent_start",
        AgentEvent::TurnStart => "turn_start",
        AgentEvent::ContextCleared { .. } => "context_cleared",
        AgentEvent::MessageStart { .. } => "message_start",
        AgentEvent::TextDelta { .. } => "text_delta",
        AgentEvent::ThinkingDelta { .. } => "thinking_delta",
        AgentEvent::AssistantTextFinalized { .. } => "assistant_text_finalized",
        AgentEvent::AssistantThinkingFinalized { .. } => "assistant_thinking_finalized",
        AgentEvent::ToolCallStarted { .. } => "tool_call_started",
        AgentEvent::ToolCallDelta { .. } => "tool_call_delta",
        AgentEvent::ToolCallCompleted { .. } => "tool_call_completed",
        AgentEvent::MessageEnd { .. } => "message_end",
        AgentEvent::Interjected { .. } => "interjected",
        AgentEvent::InputResolved { .. } => "input_resolved",
        AgentEvent::Attention { .. } => "attention",
        AgentEvent::TurnEnd => "turn_end",
        AgentEvent::Done { .. } => "done",
        AgentEvent::Error { .. } => "error",
        AgentEvent::Callout { .. } => "callout",
        AgentEvent::InputRequired { .. } => "input_required",
        AgentEvent::ContextAssembly { .. } => "context_assembly",
        AgentEvent::CompactionAssembly { .. } => "compaction_assembly",
        AgentEvent::ProviderStatus { .. } => "provider_status",
        AgentEvent::AutonomousIterationStarted { .. } => "autonomous_iteration_started",
        AgentEvent::AutonomousIterationCompleted { .. } => "autonomous_iteration_completed",
        AgentEvent::AutonomousScheduledWakeup { .. } => "autonomous_scheduled_wakeup",
        AgentEvent::AutonomousTerminated { .. } => "autonomous_terminated",
        AgentEvent::ProviderUsageLimit { .. } => "provider_usage_limit",
        AgentEvent::SpendUnaccounted { .. } => "spend_unaccounted",
        AgentEvent::ProviderSwitched { .. } => "provider_switched",
    }
}

// ============================================================================
// Behavior tests
// ============================================================================

/// B-1: single-turn no-tools.
#[tokio::test]
async fn b1_single_turn_no_tools() {
    let provider = MockProvider::new(vec![vec![
        ProviderEvent::TextDelta("hi".into()),
        ProviderEvent::Done(assistant_text("hi")),
    ]]);
    let (loop_, events_rx) = spawn_loop(provider, vec![], AgentConfig::default());

    loop_
        .send(AgentInput::UserMessage(user_msg("hello"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let outcome = loop_.join().await;
    let events = events_handle.await.expect("events drain");

    assert_eq!(outcome, Outcome::Done(StopReason::EndTurn));

    let kinds: Vec<&str> = events.iter().map(kind).collect();
    assert_eq!(
        kinds,
        vec![
            "agent_start",
            "message_start",
            "message_end",
            "turn_start",
            "context_assembly", // mu-032: emitted before provider.stream
            "provider_status",  // mu-035 Phase A: AwaitingFirstToken
            "provider_status",  // mu-035 Phase A: Streaming on first token
            "text_delta",
            "assistant_text_finalized", // mu-wk2: fires before message_start of finalized assistant text
            "message_start",
            "message_end",
            "turn_end",
            "done",
        ],
        "unexpected event sequence"
    );

    if let AgentEvent::Done { turn_count, .. } = events.last().unwrap() {
        assert_eq!(*turn_count, 1);
    } else {
        panic!("last event not Done");
    }
}

/// mu-s5h: Done event must reflect the per-turn provider stop_reason
/// (here `MaxTokens`) rather than collapsing every natural-completion
/// path to EndTurn.
#[tokio::test]
async fn s5h_done_propagates_max_tokens_from_per_turn_stop_reason() {
    let assistant = AssistantMessage {
        content: vec![ContentBlock::Text {
            text: "cut off mid-".into(),
        }],
        stop_reason: StopReason::MaxTokens,
        usage: None,
    };
    let provider = MockProvider::new(vec![vec![
        ProviderEvent::TextDelta("cut off mid-".into()),
        ProviderEvent::Done(assistant),
    ]]);
    let (loop_, events_rx) = spawn_loop(provider, vec![], AgentConfig::default());

    loop_
        .send(AgentInput::UserMessage(
            user_msg("write a long thing"),
            None,
            None,
        ))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let _outcome = loop_.join().await;
    let events = events_handle.await.expect("events drain");

    let done = events
        .iter()
        .rev()
        .find_map(|e| match e {
            AgentEvent::Done { stop_reason, .. } => Some(*stop_reason),
            _ => None,
        })
        .expect("Done event missing");
    assert_eq!(
        done,
        StopReason::MaxTokens,
        "Done.stop_reason must reflect the per-turn provider stop_reason, not collapsed to EndTurn"
    );
}

/// mu-s5h: EndTurn is still the natural-completion default when the
/// provider reports it. Regression guard so the propagation fix
/// doesn't accidentally invent a different stop_reason.
#[tokio::test]
async fn s5h_done_propagates_end_turn_when_provider_reports_end_turn() {
    let provider = MockProvider::new(vec![vec![
        ProviderEvent::TextDelta("hi".into()),
        ProviderEvent::Done(assistant_text("hi")),
    ]]);
    let (loop_, events_rx) = spawn_loop(provider, vec![], AgentConfig::default());

    loop_
        .send(AgentInput::UserMessage(user_msg("hello"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let _outcome = loop_.join().await;
    let events = events_handle.await.expect("events drain");

    let done = events
        .iter()
        .rev()
        .find_map(|e| match e {
            AgentEvent::Done { stop_reason, .. } => Some(*stop_reason),
            _ => None,
        })
        .expect("Done event missing");
    assert_eq!(done, StopReason::EndTurn);
}

/// mu-w8ap: ollama silently truncates prompts over num_ctx, so the loop
/// refuses before provider.stream instead of letting the backend produce a
/// misleading one-token length reply.
#[tokio::test]
async fn ollama_over_window_prompt_refused_before_provider_stream() {
    let (events_tx, mut events_rx) = mpsc::channel(64);
    let provider: Arc<dyn Provider> = Arc::new(MockProvider::new(vec![]).truncating_over_window());
    let approvals: PendingApprovals = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let capability: SessionCapability = Arc::new(Mutex::new(crate::capability::Capability::root()));
    let loop_ = loop_with(
        provider,
        Arc::from("ollama"),
        Arc::from("tiny-window"),
        vec![],
        AgentConfig {
            context_hard_limit: Some(1),
            ..AgentConfig::default()
        },
        events_tx,
        approvals,
        capability,
    );

    loop_
        .send(AgentInput::UserMessage(
            user_msg("this prompt is larger than the deliberately tiny test window"),
            None,
            None,
        ))
        .await
        .expect("send user message");

    let mut saw_refusal = false;
    loop {
        match timeout(Duration::from_secs(2), events_rx.recv()).await {
            Ok(Some(AgentEvent::Error { message })) => {
                saw_refusal =
                    message.contains("Refusing instead of letting ollama silently truncate");
            }
            Ok(Some(AgentEvent::Done {
                stop_reason: StopReason::Error,
                ..
            })) => break,
            Ok(Some(_)) => {}
            other => panic!("timed out or channel closed before Done(Error): {other:?}"),
        }
    }
    assert!(saw_refusal, "expected over-window refusal error");

    loop_.send(AgentInput::Cancel).await.expect("send cancel");
    assert_eq!(loop_.join().await, Outcome::Cancelled);
}

/// mu-z0jb: the over-window refusal is CAPABILITY-driven, not keyed on the
/// provider-kind string. A provider that does NOT advertise
/// `truncates_over_window_prompts` (hosted APIs reject over-window requests
/// themselves) sails past the pre-dispatch check even with a tiny hard
/// window — the request reaches the provider stream and completes.
#[tokio::test]
async fn non_truncating_provider_not_refused_over_window() {
    let (events_tx, mut events_rx) = mpsc::channel(64);
    let provider: Arc<dyn Provider> = Arc::new(MockProvider::new(vec![vec![
        ProviderEvent::TextDelta("hi".into()),
        ProviderEvent::Done(assistant_text("hi")),
    ]]));
    let approvals: PendingApprovals = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let capability: SessionCapability = Arc::new(Mutex::new(crate::capability::Capability::root()));
    let loop_ = loop_with(
        provider,
        Arc::from("openrouter"),
        Arc::from("tiny-window"),
        vec![],
        AgentConfig {
            context_hard_limit: Some(1),
            ..AgentConfig::default()
        },
        events_tx,
        approvals,
        capability,
    );

    loop_
        .send(AgentInput::UserMessage(
            user_msg("this prompt is larger than the deliberately tiny test window"),
            None,
            None,
        ))
        .await
        .expect("send user message");

    let mut saw_refusal = false;
    loop {
        match timeout(Duration::from_secs(2), events_rx.recv()).await {
            Ok(Some(AgentEvent::Error { message })) => {
                saw_refusal = message.contains("silently truncate");
            }
            Ok(Some(AgentEvent::Done { .. })) => break,
            Ok(Some(_)) => {}
            other => panic!("timed out or channel closed before Done: {other:?}"),
        }
    }
    assert!(
        !saw_refusal,
        "non-truncating provider must not trip the over-window refusal"
    );

    loop_.send(AgentInput::Cancel).await.expect("send cancel");
    let _ = loop_.join().await;
}

/// mu-tds4: pre-first-token transport errors are retryable. A transient
/// request-send failure should emit a visible retry callout, retry the same
/// provider call, and recover without operator intervention.
#[tokio::test]
async fn transient_provider_start_error_retries_and_recovers() {
    let provider = MockProvider::start_error_then(vec![
        ProviderEvent::TextDelta("ok".into()),
        ProviderEvent::Done(assistant_text("ok")),
    ]);
    let (loop_, events_rx) = spawn_loop(provider, vec![], AgentConfig::default());
    loop_
        .send(AgentInput::UserMessage(user_msg("hello"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let outcome = loop_.join().await;
    let events = events_handle.await.expect("events drain");

    assert_eq!(outcome, Outcome::Done(StopReason::EndTurn));
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::Callout { title, context_refs, .. }
            if title == "provider request retrying"
                && context_refs.iter().any(|r| r == "bead:mu-tds4")
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::TextDelta { delta } if delta == "ok"
    )));
}

/// B-6: provider error is recoverable — loop emits Error + Done(Error)
/// and stays alive for the next ask_session.
#[tokio::test]
async fn b6_provider_error_recoverable() {
    let provider = MockProvider::new(vec![
        vec![ProviderEvent::Error("rate limit".into())],
        vec![
            ProviderEvent::TextDelta("ok".into()),
            ProviderEvent::Done(assistant_text("ok")),
        ],
    ]);
    let (loop_, mut events_rx) = spawn_loop(provider, vec![], AgentConfig::default());

    loop_
        .send(AgentInput::UserMessage(user_msg("hello"), None, None))
        .await
        .expect("send");

    // Drain events until we see Done from the error recovery.
    let mut saw_error = false;
    // The loop's only non-panic exit is the Done(Error) break below, which sets
    // this true first, so the `false` init is always overwritten before the
    // assert reads it. Kept for the documenting assert.
    #[allow(unused_assignments)]
    let mut saw_done_error = false;
    loop {
        match tokio::time::timeout(std::time::Duration::from_secs(2), events_rx.recv()).await {
            Ok(Some(AgentEvent::Error { message })) if message == "rate limit" => {
                saw_error = true;
            }
            Ok(Some(AgentEvent::Done {
                stop_reason: StopReason::Error,
                ..
            })) => {
                saw_done_error = true;
                break;
            }
            Ok(Some(_)) => {}
            _ => panic!("timed out waiting for error recovery events"),
        }
    }
    assert!(saw_error, "should emit Error event");
    assert!(saw_done_error, "should emit Done(Error) after error");

    // Loop is still alive — send another message.
    loop_
        .send(AgentInput::UserMessage(user_msg("try again"), None, None))
        .await
        .expect("loop should still be alive for second ask");
}

/// B-2: single tool call followed by a text response.
#[tokio::test]
async fn b2_single_tool_call() {
    let provider = MockProvider::new(vec![
        vec![ProviderEvent::Done(assistant_tool_call(
            "t1",
            "echo",
            json!({"x": 1}),
        ))],
        vec![
            ProviderEvent::TextDelta("done".into()),
            ProviderEvent::Done(assistant_text("done")),
        ],
    ]);
    let tools = vec![MockTool::ok("echo", "echoed")];

    let (loop_, events_rx) = spawn_loop(provider, tools, AgentConfig::default());

    loop_
        .send(AgentInput::UserMessage(user_msg("hello"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let outcome = loop_.join().await;
    let events = events_handle.await.expect("events drain");

    assert_eq!(outcome, Outcome::Done(StopReason::EndTurn));

    let kinds: Vec<&str> = events.iter().map(kind).collect();
    assert_eq!(
        kinds,
        vec![
            "agent_start",
            "message_start",            // user
            "message_end",              // user
            "turn_start",               // turn 1
            "context_assembly",         // mu-032: before provider call
            "provider_status",          // mu-035: AwaitingFirstToken
            "assistant_text_finalized", // mu-wk2: fires for every assistant turn end (empty text for tool-only)
            "message_start", // assistant w/ tool call (no text first → no Streaming transition)
            "message_end",   // assistant w/ tool call
            "provider_status", // mu-035: ToolExecuting before dispatch
            "tool_call_started", // echo
            "tool_call_completed", // echo
            "turn_end",      // end turn 1
            "turn_start",    // turn 2
            "context_assembly", // mu-032: before second provider call
            "provider_status", // mu-035: AwaitingFirstToken turn 2
            "provider_status", // mu-035: Streaming on first token
            "text_delta",    // "done"
            "assistant_text_finalized", // mu-wk2: fires before message_start of finalized assistant text
            "message_start",            // assistant text
            "message_end",              // assistant text
            "turn_end",                 // end turn 2
            "done",
        ]
    );

    if let AgentEvent::Done { turn_count, .. } = events.last().unwrap() {
        assert_eq!(*turn_count, 2);
    }
}

/// mu-09z5y: `ToolCallStarted` carries the dispatched tool's
/// `Tool::working_dir` (`None` for a tool that reports none), and a call the
/// gates refuse still carries it: it records where the call would run, and
/// the refusal is the ToolResult's to say.
#[tokio::test]
async fn tool_call_started_carries_the_tools_working_dir() {
    // one assistant turn calling both tools
    let mut both = assistant_tool_call("t1", "spawner", json!({}));
    both.content
        .extend(assistant_tool_call("t2", "reader", json!({})).content);
    both.content
        .extend(assistant_tool_call("t3", "refused", json!({})).content);
    let provider = MockProvider::new(vec![
        vec![ProviderEvent::Done(both)],
        vec![
            ProviderEvent::TextDelta("done".into()),
            ProviderEvent::Done(assistant_text("done")),
        ],
    ]);
    let tools = vec![
        MockTool::ok("spawner", "ran").with_working_dir("/work/repo"),
        MockTool::ok("reader", "read"),
        MockTool::ok("refused", "never")
            .with_working_dir("/work/other")
            .with_validate_rejection("not on the allowlist"),
    ];
    let (loop_, events_rx) = spawn_loop(provider, tools, AgentConfig::default());
    loop_
        .send(AgentInput::UserMessage(user_msg("hello"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let _ = loop_.join().await;
    let events = events_handle.await.expect("events drain");

    let started: Vec<(String, Option<std::path::PathBuf>)> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::ToolCallStarted {
                tool_call_id, cwd, ..
            } => Some((tool_call_id.clone(), cwd.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        started,
        vec![
            ("t1".to_string(), Some("/work/repo".into())),
            ("t2".to_string(), None),
            ("t3".to_string(), Some("/work/other".into())),
        ]
    );
    let refused = events.iter().find_map(|e| match e {
        AgentEvent::ToolCallCompleted {
            tool_call_id,
            is_error,
            ..
        } if tool_call_id == "t3" => Some(*is_error),
        _ => None,
    });
    assert_eq!(refused, Some(true), "t3 was refused, not run");
}

/// B-5: tool error doesn't terminate; loop continues with the error
/// surfaced to the next LLM call.
#[tokio::test]
async fn b5_tool_error_continues() {
    let provider = MockProvider::new(vec![
        vec![ProviderEvent::Done(assistant_tool_call(
            "t1",
            "echo",
            json!({}),
        ))],
        vec![ProviderEvent::Done(assistant_text("acknowledged"))],
    ]);
    let tools = vec![MockTool::err("echo", "boom")];

    let (loop_, events_rx) = spawn_loop(provider, tools, AgentConfig::default());

    loop_
        .send(AgentInput::UserMessage(user_msg("hello"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let outcome = loop_.join().await;
    let events = events_handle.await.expect("events drain");

    assert_eq!(outcome, Outcome::Done(StopReason::EndTurn));

    // Tool completed with is_error: true.
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::ToolCallCompleted {
            content,
            is_error: true,
            ..
        } if content == "boom"
    )));
    // Two TurnStart events (proves loop continued past the error).
    let turn_starts = events
        .iter()
        .filter(|e| matches!(e, AgentEvent::TurnStart))
        .count();
    assert_eq!(turn_starts, 2);
}

/// B-3: iteration cap. Provider always tool-calls; loop stops at max_turns.
#[tokio::test]
async fn b3_iteration_cap() {
    let tool_call_response = vec![ProviderEvent::Done(assistant_tool_call(
        "t1",
        "echo",
        json!({}),
    ))];
    let provider = MockProvider::forever(tool_call_response);
    let tools = vec![MockTool::always_ok("echo", "ok")];

    let config = AgentConfig {
        max_turns: Some(3),
        ..AgentConfig::default()
    };
    let (loop_, events_rx) = spawn_loop(provider, tools, config);

    loop_
        .send(AgentInput::UserMessage(user_msg("hello"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let outcome = loop_.join().await;
    let events = events_handle.await.expect("events drain");

    // Post mu-035 Phase A multi-turn fix: hitting the iteration cap
    // terminates the ASK, not the session. The session returns to
    // Idle and the loop only exits cleanly when join() drops the
    // sender. So Outcome::Done(EndTurn) is the new expected value;
    // the iteration-cap effect is observable via turn_count == 3 in
    // the final Done event.
    assert_eq!(outcome, Outcome::Done(StopReason::EndTurn));

    let turn_starts = events
        .iter()
        .filter(|e| matches!(e, AgentEvent::TurnStart))
        .count();
    assert_eq!(turn_starts, 3, "expected exactly 3 TurnStart events");

    if let Some(AgentEvent::Done { turn_count, .. }) = events.last() {
        assert_eq!(*turn_count, 3);
    } else {
        panic!("last event not Done; got {:?}", events.last().map(kind));
    }
}

/// mu-779s: the iteration-cap exit emits `AgentEvent::Done {
/// stop_reason: StopReason::IterationCap }`, not `EndTurn`. Distinguishing
/// the two lets the TUI/transcript surface "turn budget exhausted" rather
/// than reporting a natural conversation end.
#[tokio::test]
async fn mu_779s_iteration_cap_done_event_uses_iteration_cap_stop_reason() {
    let tool_call_response = vec![ProviderEvent::Done(assistant_tool_call(
        "t1",
        "echo",
        json!({}),
    ))];
    let provider = MockProvider::forever(tool_call_response);
    let tools = vec![MockTool::always_ok("echo", "ok")];

    let config = AgentConfig {
        max_turns: Some(2),
        ..AgentConfig::default()
    };
    let (loop_, events_rx) = spawn_loop(provider, tools, config);

    loop_
        .send(AgentInput::UserMessage(user_msg("trigger cap"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let _outcome = loop_.join().await;
    let events = events_handle.await.expect("events drain");

    let done = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::Done {
                stop_reason,
                turn_count,
                ..
            } => Some((*stop_reason, *turn_count)),
            _ => None,
        })
        .last()
        .expect("expected a Done event after iteration cap");

    assert_eq!(
        done.0,
        StopReason::IterationCap,
        "cap-exit must report IterationCap, not {:?}",
        done.0
    );
    assert_eq!(done.1, 2, "turn_count in Done event should equal max_turns");
}

/// mu-048: a spend ceiling is enforced by the loop at the model-call
/// boundary. Each call is priced under the card in force and recorded; the
/// call that crosses the ceiling is allowed to finish, and the NEXT call is
/// refused with `Done { stop_reason: BudgetCap }` carrying the usage so
/// far. No ceiling (the default) meters nothing. The faux provider carries
/// a card only through the fixture catalog the config points at.
fn spend_fixture_catalog(priced: bool) -> Arc<crate::model_catalog::ModelCatalogConfig> {
    use figment::providers::{Format, Toml};
    let toml = if priced {
        r#"
[providers.faux]
kind = "faux"
[models.faux]
model = "faux"
[models.faux.pricing]
input_per_mtok = 1.0
output_per_mtok = 1.0
[models.faux-b]
model = "faux-b"
[models.faux-b.pricing]
input_per_mtok = 1.0
output_per_mtok = 1.0
"#
    } else {
        r#"
[providers.faux]
kind = "faux"
[models.faux]
model = "faux"
"#
    };
    Arc::new(
        figment::Figment::from(Toml::string(toml))
            .extract()
            .unwrap(),
    )
}

fn assistant_tool_call_with_usage(id: &str, input_tokens: u64) -> AssistantMessage {
    let mut m = assistant_tool_call(id, "echo", json!({}));
    m.usage = Some(crate::agent::Usage {
        input_tokens,
        output_tokens: 0,
        ..Default::default()
    });
    m
}

/// mu-048 test helpers: every `Done` as `(stop_reason, turn_count)`, the
/// last one, and the `Error` messages in order.
fn dones(events: &[AgentEvent]) -> Vec<(StopReason, u32)> {
    events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::Done {
                stop_reason,
                turn_count,
                ..
            } => Some((*stop_reason, *turn_count)),
            _ => None,
        })
        .collect()
}

fn last_done(events: &[AgentEvent]) -> (StopReason, u32) {
    *dones(events).last().expect("a Done event")
}

fn errors(events: &[AgentEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::Error { message } => Some(message.clone()),
            _ => None,
        })
        .collect()
}

fn first_error(events: &[AgentEvent]) -> String {
    errors(events).into_iter().next().expect("an Error event")
}

#[tokio::test]
async fn mu_048_spend_ceiling_stops_the_ask_after_the_crossing_call() {
    // $1/MTok in: each 400k-token call is $0.40; a $1.00 ceiling is crossed
    // on the third call (0.40, 0.80, 1.20), so the fourth is refused.
    let provider = MockProvider::forever(vec![ProviderEvent::Done(
        assistant_tool_call_with_usage("t1", 400_000),
    )]);
    let tools = vec![MockTool::always_ok("echo", "ok")];
    let config = AgentConfig {
        max_turns: Some(50),
        spend_meter: Some(crate::spend::SpendMeter::new(
            crate::spend::SpendCeiling::new(1.0, crate::spend::SpendLanes::Billed).unwrap(),
        )),
        rate_cards: Some(spend_fixture_catalog(true)),
        ..AgentConfig::default()
    };
    let (loop_, events_rx) = spawn_loop(provider, tools, config);
    loop_
        .send(AgentInput::UserMessage(user_msg("spend"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let _outcome = loop_.join().await;
    let events = events_handle.await.expect("events drain");
    let done = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::Done {
                stop_reason,
                turn_count,
                usage,
                ..
            } => Some((*stop_reason, *turn_count, *usage)),
            _ => None,
        })
        .last()
        .expect("a Done event");
    assert_eq!(done.0, StopReason::BudgetCap, "{:?}", done.0);
    assert_eq!(done.1, 3, "three calls ran: the third crossed the ceiling");
    assert_eq!(
        done.2.map(|u| u.input_tokens),
        Some(1_200_000),
        "the Done carries the usage so far"
    );
}

/// mu-048: the meter is session-lived. `/clear` empties the context and
/// refunds nothing, so a session that reached its ceiling stays stopped:
/// the next ask after a clear is refused at its first call, turn_count 0.
#[tokio::test]
async fn mu_048_a_clear_does_not_refund_a_reached_ceiling() {
    let provider = MockProvider::forever(vec![ProviderEvent::Done(
        assistant_tool_call_with_usage("t1", 400_000),
    )]);
    let tools = vec![MockTool::always_ok("echo", "ok")];
    let config = AgentConfig {
        max_turns: Some(50),
        spend_meter: Some(crate::spend::SpendMeter::new(
            crate::spend::SpendCeiling::new(1.0, crate::spend::SpendLanes::Billed).unwrap(),
        )),
        rate_cards: Some(spend_fixture_catalog(true)),
        ..AgentConfig::default()
    };
    let (loop_, mut events_rx) = spawn_loop(provider, tools, config);
    loop_
        .send(AgentInput::UserMessage(user_msg("spend"), None, None))
        .await
        .expect("send");
    // first ask: runs until the ceiling is crossed
    loop {
        let event = timeout(Duration::from_secs(5), events_rx.recv())
            .await
            .expect("timed out waiting for the first BudgetCap")
            .expect("event channel closed before the first BudgetCap");
        if let AgentEvent::Done {
            stop_reason,
            turn_count,
            ..
        } = event
        {
            assert_eq!((stop_reason, turn_count), (StopReason::BudgetCap, 3));
            break;
        }
    }
    loop_
        .send(AgentInput::ClearContext {
            reason: "test".into(),
        })
        .await
        .expect("send clear");
    loop_
        .send(AgentInput::UserMessage(user_msg("again"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let _outcome = loop_.join().await;
    let events = events_handle.await.expect("events drain");
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::ContextCleared { .. })),
        "the clear applied"
    );
    let done = last_done(&events);
    assert_eq!(
        done,
        (StopReason::BudgetCap, 0),
        "the second ask was refused at its first call: the clear refunded nothing"
    );
}

#[tokio::test]
async fn mu_048_no_ceiling_meters_nothing() {
    let provider = MockProvider::forever(vec![ProviderEvent::Done(
        assistant_tool_call_with_usage("t1", 400_000),
    )]);
    let tools = vec![MockTool::always_ok("echo", "ok")];
    let config = AgentConfig {
        max_turns: Some(5),
        rate_cards: Some(spend_fixture_catalog(true)),
        ..AgentConfig::default()
    };
    let (loop_, events_rx) = spawn_loop(provider, tools, config);
    loop_
        .send(AgentInput::UserMessage(user_msg("spend"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let _outcome = loop_.join().await;
    let events = events_handle.await.expect("events drain");
    let last = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::Done { stop_reason, .. } => Some(*stop_reason),
            _ => None,
        })
        .last()
        .expect("a Done event");
    // $2.00 of usage went by; only the turn cap stopped it
    assert_eq!(last, StopReason::IterationCap);
}

#[tokio::test]
async fn mu_048_a_ceiling_on_an_unpriceable_lane_stops_with_an_error_not_unmetered() {
    let provider = MockProvider::forever(vec![ProviderEvent::Done(
        assistant_tool_call_with_usage("t1", 400_000),
    )]);
    let tools = vec![MockTool::always_ok("echo", "ok")];
    let config = AgentConfig {
        max_turns: Some(50),
        spend_meter: Some(crate::spend::SpendMeter::new(
            crate::spend::SpendCeiling::new(1.0, crate::spend::SpendLanes::Billed).unwrap(),
        )),
        // the faux provider has no card here
        rate_cards: Some(spend_fixture_catalog(false)),
        ..AgentConfig::default()
    };
    let (loop_, events_rx) = spawn_loop(provider, tools, config);
    loop_
        .send(AgentInput::UserMessage(user_msg("spend"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let _outcome = loop_.join().await;
    let events = events_handle.await.expect("events drain");
    let err = first_error(&events);
    assert!(err.contains("no rate card"), "{err}");
    let done = last_done(&events);
    assert_eq!(
        done,
        (StopReason::Error, 0),
        "refused BEFORE the first call, not after running it unmetered"
    );
}

/// mu-048: a call the provider did not account for (usage: None) cannot be
/// metered, and an armed ceiling never runs silently unmetered: the ask
/// ends with an error after that call, and the meter fails closed — the
/// session's spend is unknown from then on, so the NEXT ask is refused
/// before its first call rather than running one more unmetered call
/// per ask.
#[tokio::test]
async fn mu_048_a_usage_less_call_under_a_ceiling_is_an_error_not_unmetered() {
    // the priced faux card, but a provider that reports no usage
    let provider = MockProvider::forever(vec![ProviderEvent::Done(assistant_tool_call(
        "t1",
        "echo",
        json!({}),
    ))]);
    let tools = vec![MockTool::always_ok("echo", "ok")];
    let config = AgentConfig {
        max_turns: Some(50),
        spend_meter: Some(crate::spend::SpendMeter::new(
            crate::spend::SpendCeiling::new(1.0, crate::spend::SpendLanes::Billed).unwrap(),
        )),
        rate_cards: Some(spend_fixture_catalog(true)),
        ..AgentConfig::default()
    };
    let (loop_, mut events_rx) = spawn_loop(provider, tools, config);
    loop_
        .send(AgentInput::UserMessage(user_msg("spend"), None, None))
        .await
        .expect("send");
    let mut first = Vec::new();
    loop {
        let event = timeout(Duration::from_secs(5), events_rx.recv())
            .await
            .expect("timed out waiting for the first ask to end")
            .expect("event channel closed before the first ask ended");
        let done = matches!(event, AgentEvent::Done { .. });
        first.push(event);
        if done {
            break;
        }
    }
    let err = first_error(&first);
    assert!(err.contains("reported no usage"), "{err}");
    let done = last_done(&first);
    assert_eq!(
        done,
        (StopReason::Error, 1),
        "the one unmeterable call ended the ask"
    );
    // the completed response is published like any other, and its tool
    // call is refused (closed by a synthetic error result), not run
    assert!(
        first
            .iter()
            .any(|e| matches!(e, AgentEvent::MessageEnd { .. })),
        "the response itself is not thrown away for missing accounting"
    );
    let refused = first
        .iter()
        .find_map(|e| match e {
            AgentEvent::ToolCallCompleted {
                content, is_error, ..
            } => Some((content.clone(), *is_error)),
            _ => None,
        })
        .expect("the tool call was closed");
    assert!(
        refused.1 && refused.0.contains("not executed"),
        "{refused:?}"
    );
    assert!(
        !first
            .iter()
            .any(|e| matches!(e, AgentEvent::ToolCallStarted { .. })),
        "the unaccounted call's tool was never started"
    );

    // a second ask on the same session: refused at preflight, no call runs
    loop_
        .send(AgentInput::UserMessage(user_msg("again"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let _outcome = loop_.join().await;
    let events = events_handle.await.expect("events drain");
    let err = first_error(&events);
    assert!(err.contains("not accounted for"), "{err}");
    let done = last_done(&events);
    assert_eq!(
        done,
        (StopReason::Error, 0),
        "the meter failed closed: the second ask ran no call"
    );
}

/// mu-048: a stream the provider ACCEPTED and then broke (here: before any
/// output — prefill is billable and a stall or an in-stream error says
/// nothing about it) reported no usage — unknown money. Under a ceiling
/// the meter fails closed: the next ask is refused before its first call.
#[tokio::test]
async fn mu_048_an_accepted_stream_that_broke_fails_the_meter_closed() {
    let provider = MockProvider::new(vec![
        vec![ProviderEvent::Error(
            "usage_limit_reached mid-stream".into(),
        )],
        vec![
            ProviderEvent::TextDelta("never".into()),
            ProviderEvent::Done(assistant_text("never")),
        ],
    ]);
    let config = AgentConfig {
        max_turns: Some(50),
        spend_meter: Some(crate::spend::SpendMeter::new(
            crate::spend::SpendCeiling::new(1.0, crate::spend::SpendLanes::Billed).unwrap(),
        )),
        rate_cards: Some(spend_fixture_catalog(true)),
        ..AgentConfig::default()
    };
    let (loop_, mut events_rx) = spawn_loop(provider, vec![], config);
    loop_
        .send(AgentInput::UserMessage(user_msg("one"), None, None))
        .await
        .expect("send");
    // ask one ends before ask two is sent: back-to-back user messages
    // would otherwise share one call
    let mut events = Vec::new();
    loop {
        let event = timeout(Duration::from_secs(5), events_rx.recv())
            .await
            .expect("timed out waiting for ask one to end")
            .expect("event channel closed before ask one ended");
        let done = matches!(event, AgentEvent::Done { .. });
        events.push(event);
        if done {
            break;
        }
    }
    loop_
        .send(AgentInput::UserMessage(user_msg("two"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let _outcome = loop_.join().await;
    events.extend(events_handle.await.expect("events drain"));
    let dones = dones(&events);
    assert_eq!(
        dones,
        vec![(StopReason::Error, 1), (StopReason::Error, 0)],
        "the broken stream ended ask one; ask two was refused before any call"
    );
    let errs = errors(&events);
    assert!(errs[0].contains("mid-stream"), "{errs:?}");
    assert!(errs[1].contains("not accounted for"), "{errs:?}");
    // the lock's durable half: the marker precedes the Error that ends ask one
    let marker = events
        .iter()
        .position(|e| matches!(e, AgentEvent::SpendUnaccounted { calls: 1 }))
        .expect("a SpendUnaccounted marker");
    let first_error = events
        .iter()
        .position(|e| matches!(e, AgentEvent::Error { .. }))
        .expect("the Error");
    assert!(
        marker < first_error,
        "marker at {marker}, error at {first_error}"
    );
    assert!(
        !events.iter().any(|e| matches!(
            e,
            AgentEvent::MessageEnd {
                message: AgentMessage::Assistant(_)
            }
        )),
        "no assistant message completed: ask one broke mid-stream, ask two never ran"
    );
}

/// mu-048: under a ceiling an ACCEPTED stream that broke with a retryable
/// error before its first token is NOT retried — the retry would be a
/// second billable request after the spend became unknown, past the
/// one-request overshoot bound. Exactly one request is accepted, it is
/// marked unaccounted, and the session locks. (Without a ceiling the same
/// shape retries and recovers: `stream_error_before_first_token_retries_and_succeeds`.)
#[tokio::test]
async fn mu_048_a_ceiling_does_not_retry_an_accepted_stream_that_broke() {
    let provider = MockProvider::new(vec![
        vec![ProviderEvent::Error(
            "server_is_overloaded (http 503)".to_owned(),
        )],
        vec![
            ProviderEvent::TextDelta("never".into()),
            ProviderEvent::Done(assistant_text("never")),
        ],
    ]);
    let config = AgentConfig {
        max_turns: Some(50),
        spend_meter: Some(crate::spend::SpendMeter::new(
            crate::spend::SpendCeiling::new(1.0, crate::spend::SpendLanes::Billed).unwrap(),
        )),
        rate_cards: Some(spend_fixture_catalog(true)),
        ..AgentConfig::default()
    };
    let (loop_, events_rx) = spawn_loop(provider, vec![], config);
    loop_
        .send(AgentInput::UserMessage(user_msg("one"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let _outcome = loop_.join().await;
    let events = events_handle.await.expect("events drain");
    assert!(
        !events.iter().any(|e| matches!(
            e,
            AgentEvent::Callout { title, .. } if title.contains("retrying")
        )),
        "no retry under a ceiling"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::SpendUnaccounted { calls: 1 })),
        "the one accepted request is unaccounted"
    );
    let done = last_done(&events);
    assert_eq!(done, (StopReason::Error, 1));
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AgentEvent::TextDelta { delta } if delta == "never")),
        "the second response never streamed"
    );
}

/// mu-048: under a ceiling a `stream()` error is not retried either — a
/// transport failure while awaiting the response headers can follow the
/// server accepting the request, so the dispatch is unknown money like
/// any other: marked, logged, and the session locks. (Without a ceiling
/// the same shape retries and recovers:
/// `transient_provider_start_error_retries_and_recovers`.)
#[tokio::test]
async fn mu_048_a_ceiling_does_not_retry_a_start_error_either() {
    let provider = MockProvider::start_error_then(vec![
        ProviderEvent::TextDelta("never".into()),
        ProviderEvent::Done(assistant_text("never")),
    ]);
    let config = AgentConfig {
        max_turns: Some(50),
        spend_meter: Some(crate::spend::SpendMeter::new(
            crate::spend::SpendCeiling::new(1.0, crate::spend::SpendLanes::Billed).unwrap(),
        )),
        rate_cards: Some(spend_fixture_catalog(true)),
        ..AgentConfig::default()
    };
    let (loop_, events_rx) = spawn_loop(provider, vec![], config);
    loop_
        .send(AgentInput::UserMessage(user_msg("one"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let _outcome = loop_.join().await;
    let events = events_handle.await.expect("events drain");
    assert!(
        !events.iter().any(|e| matches!(
            e,
            AgentEvent::Callout { title, .. } if title.contains("retrying")
        )),
        "no retry under a ceiling"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::SpendUnaccounted { calls: 1 })),
        "the one dispatch is unaccounted"
    );
    assert_eq!(dones(&events), vec![(StopReason::Error, 1)]);
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AgentEvent::TextDelta { delta } if delta == "never")),
        "the retry never ran"
    );
}

/// mu-048: a full Cancel mid-dispatch ends the session, and the dispatched
/// request may have been billed: the durable marker is written before the
/// loop returns, so a resume from that log locks.
#[tokio::test]
async fn mu_048_a_full_cancel_mid_dispatch_writes_the_unaccounted_marker() {
    let provider = MockProvider::pending();
    let config = AgentConfig {
        spend_meter: Some(crate::spend::SpendMeter::new(
            crate::spend::SpendCeiling::new(1.0, crate::spend::SpendLanes::Billed).unwrap(),
        )),
        rate_cards: Some(spend_fixture_catalog(true)),
        ..AgentConfig::default()
    };
    let (loop_, events_rx) = spawn_loop(provider, vec![], config);
    loop_
        .send(AgentInput::UserMessage(user_msg("hello"), None, None))
        .await
        .expect("send user");
    tokio::time::sleep(Duration::from_millis(20)).await;
    loop_.send(AgentInput::Cancel).await.expect("send cancel");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let outcome = timeout(Duration::from_millis(500), loop_.join())
        .await
        .expect("loop did not terminate within 500ms");
    let events = events_handle.await.expect("events drain");
    assert_eq!(outcome, Outcome::Cancelled);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::SpendUnaccounted { calls: 1 })),
        "the cancelled dispatch is marked before the loop returns"
    );
}

/// mu-048: a continuation (the daemon's resume bootstrap: explicit
/// provenance, not inferred from history — a resume after `/clear` starts
/// empty) that arms a FRESH meter is locked at loop start — the session's spend
/// is in its log, and a caller that did not restore it does not get to
/// grant a fresh allowance. The first ask is refused before any call.
#[tokio::test]
async fn mu_048_a_continuation_with_a_fresh_meter_is_locked_not_granted_a_fresh_allowance() {
    let provider = MockProvider::forever(vec![ProviderEvent::Done(
        assistant_tool_call_with_usage("t1", 400_000),
    )]);
    let tools = vec![MockTool::always_ok("echo", "ok")];
    let config = AgentConfig {
        max_turns: Some(50),
        continuation: true,
        spend_meter: Some(crate::spend::SpendMeter::new(
            crate::spend::SpendCeiling::new(1.0, crate::spend::SpendLanes::Billed).unwrap(),
        )),
        rate_cards: Some(spend_fixture_catalog(true)),
        ..AgentConfig::default()
    };
    let (loop_, events_rx) = spawn_loop(provider, tools, config);
    loop_
        .send(AgentInput::UserMessage(user_msg("spend"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let _outcome = loop_.join().await;
    let events = events_handle.await.expect("events drain");
    let err = first_error(&events);
    assert!(err.contains("without its spend history"), "{err}");
    let done = last_done(&events);
    assert_eq!(done, (StopReason::Error, 0), "no call ran");
}

/// mu-048: a continuation that arms a meter RESTORED from its log
/// projection continues from the logged figure: $0.80 already spent, so
/// the first $0.40 call crosses a $1.00 ceiling and the second is refused.
#[tokio::test]
async fn mu_048_a_continuation_with_a_restored_meter_continues_from_the_logged_spend() {
    use crate::pricing::{CostBasis, CostLane, SessionCost};
    let provider = MockProvider::forever(vec![ProviderEvent::Done(
        assistant_tool_call_with_usage("t1", 400_000),
    )]);
    let tools = vec![MockTool::always_ok("echo", "ok")];
    let logged = crate::session_cost::CostProjection {
        session: SessionCost {
            usd: 0.80,
            basis: CostBasis::PerCall,
            lane: CostLane::Billed,
        },
        last_ask: None,
    };
    let config = AgentConfig {
        max_turns: Some(50),
        continuation: true,
        spend_meter: Some(crate::spend::SpendMeter::from_projection(
            crate::spend::SpendCeiling::new(1.0, crate::spend::SpendLanes::Billed).unwrap(),
            &logged,
        )),
        rate_cards: Some(spend_fixture_catalog(true)),
        ..AgentConfig::default()
    };
    let (loop_, events_rx) = spawn_loop(provider, tools, config);
    loop_
        .send(AgentInput::UserMessage(user_msg("spend"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let _outcome = loop_.join().await;
    let events = events_handle.await.expect("events drain");
    let done = last_done(&events);
    assert_eq!(
        done,
        (StopReason::BudgetCap, 1),
        "one call on top of the logged $0.80 crossed the ceiling"
    );
}

/// The faux mock with a registered usage convention, so the meter's
/// pricing can be checked against the live provider's semantics rather
/// than the catalog card's default.
struct MockProviderWithSemantics {
    inner: MockProvider,
    semantics: crate::agent::capabilities::UsageSemantics,
}

#[async_trait]
impl Provider for MockProviderWithSemantics {
    fn capabilities(&self) -> crate::agent::capabilities::ProviderCapabilities {
        crate::agent::capabilities::ProviderCapabilities {
            usage_semantics: self.semantics.clone(),
            ..self.inner.capabilities()
        }
    }

    async fn stream(
        &self,
        system_prompt: Option<&str>,
        effort: Option<&str>,
        input: MessageInput<'_>,
        tools: &[ToolSpec],
        cancel_rx: oneshot::Receiver<()>,
    ) -> Result<BoxStream<'static, ProviderEvent>, ProviderError> {
        self.inner
            .stream(system_prompt, effort, input, tools, cancel_rx)
            .await
    }
}

/// mu-048: the meter prices under the live provider's registered usage
/// semantics, the same figure mu-047 gives the event log — not the
/// catalog card's default inclusion flags. The faux card (no
/// `usage_semantics` string) says cache reads are a disjoint bucket; the
/// provider declares them INCLUDED in `input_tokens`. Each call reports
/// 400k input of which 400k were cache reads at ratio 1.0: $0.80 under
/// the card's default (double-counted), $0.40 under the provider's
/// declaration. A $1.00 ceiling is crossed on call 3, not call 2.
#[tokio::test]
async fn mu_048_the_meter_prices_under_the_live_provider_semantics() {
    let mut msg = assistant_tool_call("t1", "echo", json!({}));
    msg.usage = Some(crate::agent::Usage {
        input_tokens: 400_000,
        output_tokens: 0,
        cache_read_input_tokens: Some(400_000),
        ..Default::default()
    });
    let provider: Arc<dyn Provider> = Arc::new(MockProviderWithSemantics {
        inner: MockProvider::forever(vec![ProviderEvent::Done(msg)]),
        semantics: crate::agent::capabilities::UsageSemantics {
            cache_read_in_input: Some(true),
            ..Default::default()
        },
    });
    let tools: Vec<Arc<dyn Tool>> = vec![Arc::new(MockTool::always_ok("echo", "ok"))];
    let config = AgentConfig {
        max_turns: Some(50),
        spend_meter: Some(crate::spend::SpendMeter::new(
            crate::spend::SpendCeiling::new(1.0, crate::spend::SpendLanes::Billed).unwrap(),
        )),
        rate_cards: Some(spend_fixture_catalog(true)),
        ..AgentConfig::default()
    };
    let (events_tx, events_rx) = mpsc::channel(64);
    let approvals: PendingApprovals = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let capability: SessionCapability = Arc::new(Mutex::new(crate::capability::Capability::root()));
    let loop_ = loop_with(
        provider,
        Arc::from("faux"),
        Arc::from("faux"),
        tools,
        config,
        events_tx,
        approvals,
        capability,
    );
    loop_
        .send(AgentInput::UserMessage(user_msg("spend"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let _outcome = loop_.join().await;
    let events = events_handle.await.expect("events drain");
    let done = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::Done {
                stop_reason,
                turn_count,
                ..
            } => Some((*stop_reason, *turn_count)),
            _ => None,
        })
        .last()
        .expect("a Done event");
    assert_eq!(
        done,
        (StopReason::BudgetCap, 3),
        "priced at $0.40/call under the provider's semantics, not $0.80 under the card's default"
    );
}

/// mu-frvot: the last turn under the cap is an ANSWER turn. Every turn
/// carries the tool definitions (Anthropic refuses tool-bearing history
/// without them); turn N additionally carries FINAL_ANSWER_PREAMBLE as the
/// LAST message of the PROJECTED input — a user-role span after the tool
/// result, the channel providers render — and never as system content,
/// which Anthropic hoists ahead of the cache prefix. The answer on that
/// turn is delivered, and the ask ends under the cap's own label so
/// receipts still show the budget was the limit.
#[tokio::test]
async fn mu_frvot_final_turn_carries_the_preamble_and_delivers_the_answer() {
    let tool_call = vec![ProviderEvent::Done(assistant_tool_call(
        "t1",
        "echo",
        json!({}),
    ))];
    let provider = MockProvider::new(vec![
        tool_call.clone(),
        tool_call,
        vec![
            ProviderEvent::TextDelta("verdict: approve".to_owned()),
            ProviderEvent::Done(assistant_text("verdict: approve")),
        ],
    ]);
    let calls = provider.calls_handle();
    let tools = vec![MockTool::always_ok("echo", "ok")];
    let config = AgentConfig {
        max_turns: Some(3),
        ..AgentConfig::default()
    };
    let (loop_, events_rx) = spawn_loop(provider, tools, config);

    loop_
        .send(AgentInput::UserMessage(user_msg("review this"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let _ = loop_.join().await;
    let events = events_handle.await.expect("events drain");

    let seen = calls.lock().expect("mutex poisoned").clone();
    assert_eq!(seen.len(), 3, "three model calls: {seen:?}");
    assert!(
        seen.iter().all(|c| c.tool_count == 1),
        "every turn keeps the tool definitions: {seen:?}"
    );
    for (i, c) in seen.iter().take(2).enumerate() {
        assert!(
            !c.projected_system.iter().any(|m| m.contains("FINAL TURN"))
                && !c
                    .last_message
                    .as_ref()
                    .is_some_and(|(_, text, _)| text.contains("FINAL TURN")),
            "turn {} is an ordinary turn: {:?}",
            i + 1,
            c
        );
    }
    assert!(
        !seen[2]
            .projected_system
            .iter()
            .any(|m| m.contains("FINAL TURN")),
        "the preamble is never system content (Anthropic would hoist it ahead of the cache prefix)"
    );
    let (role, text, span_ids) = seen[2]
        .last_message
        .clone()
        .expect("the answer turn has a projected input");
    assert_eq!(
        role,
        ProviderRole::User,
        "the preamble is a user-role message"
    );
    assert_eq!(text, super::FINAL_ANSWER_PREAMBLE);
    assert_eq!(
        span_ids,
        vec![super::FINAL_ANSWER_SPAN_ID.to_owned()],
        "the preamble is the last span of the projection, after the tool result"
    );
    assert!(
        !seen[2]
            .system_prompt
            .as_deref()
            .unwrap_or("")
            .contains("FINAL TURN"),
        "the ignored system_prompt argument is left alone"
    );

    let answered = events.iter().any(
        |e| matches!(e, AgentEvent::TextDelta { delta } if delta.contains("verdict: approve")),
    );
    assert!(
        answered,
        "the model's final-turn answer is delivered: {:?}",
        events.iter().map(kind).collect::<Vec<_>>()
    );
    let callout = events
        .iter()
        .any(|e| matches!(e, AgentEvent::Callout { title, .. } if title == "final answer turn"));
    assert!(callout, "the answer turn is announced as a callout");
    let done = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::Done {
                stop_reason,
                turn_count,
                ..
            } => Some((*stop_reason, *turn_count)),
            _ => None,
        })
        .last()
        .expect("a Done event");
    assert_eq!(
        done,
        (StopReason::IterationCap, 3),
        "an answer on the answer turn still ends the ask as IterationCap"
    );
}

/// mu-frvot: `final_answer_turn = false` is the pre-mu-frvot loop — no
/// preamble on any turn, and the cap trips without a reply.
#[tokio::test]
async fn mu_frvot_disabled_sends_no_preamble() {
    let tool_call = vec![ProviderEvent::Done(assistant_tool_call(
        "t1",
        "echo",
        json!({}),
    ))];
    let provider = MockProvider::forever(tool_call);
    let calls = provider.calls_handle();
    let tools = vec![MockTool::always_ok("echo", "ok")];
    let config = AgentConfig {
        max_turns: Some(3),
        final_answer_turn: false,
        ..AgentConfig::default()
    };
    let (loop_, events_rx) = spawn_loop(provider, tools, config);
    loop_
        .send(AgentInput::UserMessage(user_msg("hello"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let _ = loop_.join().await;
    let events = events_handle.await.expect("events drain");

    let seen = calls.lock().expect("mutex poisoned").clone();
    assert_eq!(seen.len(), 3);
    assert!(
        seen.iter().all(|c| c.tool_count == 1
            && !c
                .last_message
                .as_ref()
                .is_some_and(|(_, text, _)| text.contains("FINAL TURN"))),
        "no turn is an answer turn when the knob is off: {seen:?}"
    );
    assert!(
        !events.iter().any(
            |e| matches!(e, AgentEvent::Callout { title, .. } if title == "final answer turn")
        ),
        "no answer-turn callout when the knob is off"
    );
}

/// mu-frvot: a cap of one has no earlier turn to have spent a budget, so
/// its single turn is an ordinary turn — no preamble, and an answer on it
/// is a plain `EndTurn`, not a cap exit (mu-049's carried-input test
/// depends on this).
#[tokio::test]
async fn mu_frvot_a_cap_of_one_has_no_answer_turn() {
    let provider = MockProvider::new(vec![vec![ProviderEvent::Done(assistant_text("hi"))]]);
    let calls = provider.calls_handle();
    let config = AgentConfig {
        max_turns: Some(1),
        ..AgentConfig::default()
    };
    let (loop_, events_rx) = spawn_loop(provider, vec![], config);
    loop_
        .send(AgentInput::UserMessage(user_msg("hello"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let _ = loop_.join().await;
    let events = events_handle.await.expect("events drain");
    let seen = calls.lock().expect("mutex poisoned").clone();
    assert_eq!(seen.len(), 1);
    assert!(
        !seen[0]
            .last_message
            .as_ref()
            .is_some_and(|(_, text, _)| text.contains("FINAL TURN")),
        "no preamble on the only turn: {seen:?}"
    );
    let done = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::Done { stop_reason, .. } => Some(*stop_reason),
            _ => None,
        })
        .last();
    assert_eq!(done, Some(StopReason::EndTurn));
}

/// mu-frvot: a model that ignores the preamble and calls a tool on the
/// answer turn is not refused — the definitions are still attached, the
/// call runs as usual and the cap trips afterwards exactly as before (the
/// only change is what the model was told). This is also what keeps the
/// older cap tests' shape valid.
#[tokio::test]
async fn mu_frvot_tool_call_on_the_answer_turn_still_trips_the_cap() {
    let tool_call = vec![ProviderEvent::Done(assistant_tool_call(
        "t1",
        "echo",
        json!({}),
    ))];
    let provider = MockProvider::forever(tool_call);
    let calls = provider.calls_handle();
    let tools = vec![MockTool::always_ok("echo", "ok")];
    let config = AgentConfig {
        max_turns: Some(2),
        ..AgentConfig::default()
    };
    let (loop_, events_rx) = spawn_loop(provider, tools, config);
    loop_
        .send(AgentInput::UserMessage(user_msg("hello"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let _ = loop_.join().await;
    let events = events_handle.await.expect("events drain");

    let seen = calls.lock().expect("mutex poisoned").clone();
    assert_eq!(seen.len(), 2);
    assert_eq!(
        seen[1].tool_count, 1,
        "the answer turn still defines the tools"
    );
    assert!(
        seen[1]
            .last_message
            .as_ref()
            .is_some_and(|(_, text, _)| text == super::FINAL_ANSWER_PREAMBLE),
        "the answer turn told the model not to call them"
    );
    let tool_runs = events
        .iter()
        .filter(|e| matches!(e, AgentEvent::ToolCallStarted { .. }))
        .count();
    assert_eq!(tool_runs, 2, "the ignored preamble's tool call still ran");
    let done = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::Done {
                stop_reason,
                turn_count,
                ..
            } => Some((*stop_reason, *turn_count)),
            _ => None,
        })
        .last()
        .expect("a Done event");
    assert_eq!(done, (StopReason::IterationCap, 2));
}

/// bead mu-openai-stream-retry-y0dw: a retryable error event arriving on
/// the stream BEFORE any output token re-runs the provider call (same
/// attempt budget as start-error retry) instead of failing the ask.
#[tokio::test]
async fn stream_error_before_first_token_retries_and_succeeds() {
    let provider = MockProvider::new(vec![
        vec![ProviderEvent::Error(
            "rate_limit_exceeded: Rate limit reached. Please try again in 0.05s. (http 429)"
                .to_owned(),
        )],
        vec![ProviderEvent::Done(assistant_text(
            "second attempt answered",
        ))],
    ]);
    let (loop_, events_rx) = spawn_loop(provider, vec![], AgentConfig::default());

    loop_
        .send(AgentInput::UserMessage(user_msg("hello"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let _ = loop_.join().await;
    let events = events_handle.await.expect("events drain");

    let retried = events.iter().any(|e| {
        matches!(
            e,
            AgentEvent::Callout { title, .. } if title == "provider stream retrying"
        )
    });
    assert!(retried, "expected a stream-retry callout");
    assert!(
        !events.iter().any(|e| matches!(e, AgentEvent::Error { .. })),
        "retryable pre-token stream error must not fail the ask"
    );
    let answered = events.iter().any(|e| {
        match e {
        AgentEvent::MessageEnd {
            message: AgentMessage::Assistant(msg),
        } => msg.content.iter().any(|b| {
            matches!(b, ContentBlock::Text { text } if text.contains("second attempt answered"))
        }),
        _ => false,
    }
    });
    assert!(answered, "second attempt should answer the ask");
}

/// Once output has streamed, an error fails the ask — re-running would
/// duplicate already-emitted deltas.
#[tokio::test]
async fn stream_error_after_first_token_fails_the_ask() {
    let provider = MockProvider::new(vec![
        vec![
            ProviderEvent::TextDelta("partial ".to_owned()),
            ProviderEvent::Error("server_is_overloaded (http 503)".to_owned()),
        ],
        vec![ProviderEvent::Done(assistant_text("must not be reached"))],
    ]);
    let (loop_, events_rx) = spawn_loop(provider, vec![], AgentConfig::default());

    loop_
        .send(AgentInput::UserMessage(user_msg("hello"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let _ = loop_.join().await;
    let events = events_handle.await.expect("events drain");

    assert!(
        events.iter().any(|e| matches!(e, AgentEvent::Error { .. })),
        "post-token stream error must fail the ask"
    );
    assert!(
        !events.iter().any(|e| matches!(
            e,
            AgentEvent::Callout { title, .. } if title == "provider stream retrying"
        )),
        "post-token stream error must not retry"
    );
}

/// Quota-window errors are not transient; they surface immediately.
#[tokio::test]
async fn non_retryable_stream_error_fails_immediately() {
    let provider = MockProvider::new(vec![
        vec![ProviderEvent::Error(
            "usage_limit_reached: The usage limit has been reached (http 429)".to_owned(),
        )],
        vec![ProviderEvent::Done(assistant_text("must not be reached"))],
    ]);
    let (loop_, events_rx) = spawn_loop(provider, vec![], AgentConfig::default());

    loop_
        .send(AgentInput::UserMessage(user_msg("hello"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let _ = loop_.join().await;
    let events = events_handle.await.expect("events drain");

    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::Error { message } if message.contains("usage_limit_reached"))),
        "non-retryable error must surface"
    );
    assert!(
        !events.iter().any(|e| matches!(
            e,
            AgentEvent::Callout { title, .. } if title == "provider stream retrying"
        )),
        "non-retryable error must not retry"
    );
}

/// mu-197pd: a stream that never produces a byte (half-open connection
/// to a dead peer) must not hang the session forever. Before the first
/// token the stall is retryable — each attempt gets a fresh
/// connection — and the attempt cap then surfaces an error.
#[tokio::test(start_paused = true)]
async fn stalled_stream_before_first_token_retries_then_errors() {
    let provider = MockProvider::pending_times(3);
    let (loop_, events_rx) = spawn_loop(provider, vec![], AgentConfig::default());

    loop_
        .send(AgentInput::UserMessage(user_msg("hello"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let _ = loop_.join().await;
    let events = events_handle.await.expect("events drain");

    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::Error { message } if message.contains("stalled"))),
        "silent stream must surface a stall error, not hang"
    );
    let retries = events
        .iter()
        .filter(|e| {
            matches!(
                e,
                AgentEvent::Callout { title, .. } if title == "provider stream stalled — retrying"
            )
        })
        .count();
    assert_eq!(retries, 2, "attempts 1 and 2 retry; attempt 3 errors out");
}

/// mu-197pd: a peer that dies AFTER bytes flowed is a hard error (no
/// retry — partial output would be silently re-billed and re-generated),
/// surfaced within the mid-stream deadline instead of sleeping forever.
#[tokio::test(start_paused = true)]
async fn stalled_stream_mid_stream_errors_without_retry() {
    let provider =
        MockProvider::events_then_hang(vec![ProviderEvent::TextDelta("partial ".into())]);
    let (loop_, events_rx) = spawn_loop(provider, vec![], AgentConfig::default());

    loop_
        .send(AgentInput::UserMessage(user_msg("hello"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let _ = loop_.join().await;
    let events = events_handle.await.expect("events drain");

    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::Error { message } if message.contains("stalled"))),
        "mid-stream stall must surface an error"
    );
    assert!(
        !events.iter().any(|e| matches!(
            e,
            AgentEvent::Callout { title, .. } if title == "provider stream stalled — retrying"
        )),
        "mid-stream stall must not retry"
    );
}

/// bead mu-autonomy-turn-budget-wedge-6tnp: the per-ask max_turns cap
/// tripping INSIDE an autonomous run must terminate the run —
/// AutonomousTerminated is what clears the daemon-side autonomy_active
/// gate. Without it the session wedges: the TUI says "say continue"
/// while ask_session is refused. Observed live on daemon
/// 258fee87b0ce912c (2026-08-12).
#[tokio::test]
async fn turn_budget_inside_autonomy_terminates_run_and_later_ask_runs() {
    let tool_turn = || {
        vec![ProviderEvent::Done(assistant_tool_call(
            "t1",
            "echo",
            json!({}),
        ))]
    };
    let provider = MockProvider::new(vec![
        tool_turn(), // autonomous iteration, turn 1
        tool_turn(), // turn 2 — next turn-start trips the cap
        vec![ProviderEvent::Done(assistant_text("later ask accepted"))],
    ]);
    let tools = vec![MockTool::always_ok("echo", "ok")];
    let config = AgentConfig {
        max_turns: Some(2),
        ..AgentConfig::default()
    };
    let (loop_, mut events_rx) =
        spawn_loop_with_autonomy(provider, tools, config, autonomy_allowed(10));

    loop_
        .send(AgentInput::StartAutonomous {
            goal: "burn the turn budget".to_owned(),
            options: crate::protocol::AutonomyOptions::default(),
        })
        .await
        .expect("send autonomous start");

    let mut events = Vec::new();
    loop {
        let event = timeout(Duration::from_secs(1), events_rx.recv())
            .await
            .expect("timed out waiting for budget termination")
            .expect("event channel closed before budget termination");
        let done = matches!(
            event,
            AgentEvent::Done {
                stop_reason: StopReason::IterationCap,
                ..
            }
        );
        events.push(event);
        if done {
            break;
        }
    }

    // The wedge fix: termination precedes the cap Done, with the budget
    // reason — not IterationCap (the autonomous iteration bound).
    let terminate_idx = events
        .iter()
        .position(|e| matches!(e, AgentEvent::AutonomousTerminated { .. }))
        .expect("cap inside autonomy must emit AutonomousTerminated");
    match &events[terminate_idx] {
        AgentEvent::AutonomousTerminated { reason } => assert!(
            matches!(reason, AutonomousTerminationReason::TurnBudgetExhausted),
            "expected TurnBudgetExhausted, got {reason:?}"
        ),
        other => panic!("unexpected: {other:?}"),
    }
    assert_eq!(
        terminate_idx,
        events.len() - 2,
        "AutonomousTerminated must immediately precede the cap Done"
    );

    // The session is interactive again: a later ask must be accepted
    // and answered (pre-fix, serve would refuse it on autonomy_active).
    loop_
        .send(AgentInput::UserMessage(
            user_msg("are you idle now?"),
            None,
            None,
        ))
        .await
        .expect("later ask should be accepted by the live loop");

    let events_handle = tokio::spawn(collect_events(events_rx));
    let _ = loop_.join().await;
    events.extend(events_handle.await.expect("events drain"));

    let later_answered = events.iter().any(|e| match e {
        AgentEvent::MessageEnd {
            message: AgentMessage::Assistant(msg),
        } => msg.content.iter().any(|block| {
            matches!(
                block,
                ContentBlock::Text { text } if text.contains("later ask accepted")
            )
        }),
        _ => false,
    });
    assert!(later_answered, "later ask did not run to completion");
    let terminates = events
        .iter()
        .filter(|e| matches!(e, AgentEvent::AutonomousTerminated { .. }))
        .count();
    assert_eq!(terminates, 1, "exactly one termination for the run");
}

/// mu-779s: per-provider max_turns defaults. Anthropic stays at 20;
/// OpenAI bumps to 35 because in practice OpenAI models dispatch
/// noticeably more tool calls per task than Anthropic; openrouter
/// sits in the middle; unknown providers fall through to the
/// conservative default.
#[test]
fn default_max_turns_for_returns_provider_aware_defaults() {
    use super::default_max_turns_for;
    assert_eq!(default_max_turns_for("anthropic_api"), 20);
    assert_eq!(default_max_turns_for("anthropic_oauth"), 20);
    assert_eq!(default_max_turns_for("openai_api"), 35);
    assert_eq!(default_max_turns_for("openai_codex"), 35);
    assert_eq!(default_max_turns_for("openrouter"), 30);
    assert_eq!(default_max_turns_for("faux"), 20);
    assert_eq!(default_max_turns_for("not_a_real_provider_kind"), 20);
}

// ============================================================================
// mu-049: usage-limit fallback
// ============================================================================

fn usage_limit(plan: &str, resets: u64) -> crate::agent::UsageLimit {
    crate::agent::UsageLimit {
        plan_type: Some(plan.into()),
        resets_in_seconds: Some(resets),
        message: format!("codex usage limit reached (plan {plan})"),
    }
}

fn fallback_route(provider: MockProvider, kind: &str, model: &str) -> FallbackRoute {
    let built: Arc<dyn Provider> = Arc::new(provider);
    FallbackRoute {
        build: Arc::new(move || Ok(built.clone())),
        provider_kind: Arc::from(kind),
        model: Arc::from(model),
        max_output_tokens: 0,
        context_soft_limit: 0,
        context_hard_limit: 0,
    }
}

/// mu-049: the lane reports its cap mid-ask; the session switches to the
/// fallback route and the same call is re-issued there — the caller sees
/// a switch (durable cap record, `ProviderSwitched`, a `fallback` callout)
/// and an answer, not an error.
#[tokio::test]
async fn mu_049_a_usage_cap_switches_to_the_fallback_route_and_reissues_the_call() {
    let capped = MockProvider::new(vec![vec![ProviderEvent::UsageLimit(usage_limit(
        "pro", 7_800,
    ))]]);
    let fallback = MockProvider::new(vec![vec![
        ProviderEvent::TextDelta("from the fallback".into()),
        ProviderEvent::Done(assistant_text("from the fallback")),
    ]]);
    let config = AgentConfig {
        fallback_routes: vec![fallback_route(fallback, "anthropic_oauth", "opus")],
        ..AgentConfig::default()
    };
    let (loop_, events_rx) = spawn_loop(capped, vec![], config);
    loop_
        .send(AgentInput::UserMessage(user_msg("hello"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let outcome = loop_.join().await;
    let events = events_handle.await.expect("events drain");
    assert_eq!(outcome, Outcome::Done(StopReason::EndTurn));
    let kinds: Vec<&str> = events.iter().map(kind).collect();
    let at = |k: &str| {
        kinds
            .iter()
            .position(|x| *x == k)
            .unwrap_or_else(|| panic!("no {k} in {kinds:?}"))
    };
    assert!(
        at("provider_usage_limit") < at("provider_switched"),
        "{kinds:?}"
    );
    assert!(at("provider_switched") < at("text_delta"), "{kinds:?}");
    assert!(
        !events.iter().any(|e| matches!(e, AgentEvent::Error { .. })),
        "no error surfaced: {kinds:?}"
    );
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::ProviderUsageLimit { provider_kind, plan_type: Some(p), resets_in_seconds: Some(7_800), .. }
            if provider_kind.as_ref() == "faux" && p == "pro"
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::ProviderSwitched { old_provider_kind, new_provider_kind, new_model, .. }
            if old_provider_kind.as_ref() == "faux"
                && new_provider_kind.as_ref() == "anthropic_oauth"
                && new_model.as_ref() == "opus"
    )));
    let callout = events
        .iter()
        .find_map(|e| match e {
            AgentEvent::Callout { category, body, .. } if category == "fallback" => {
                Some(body.clone())
            }
            _ => None,
        })
        .expect("a fallback callout");
    assert_eq!(callout["model"], "opus");
    assert!(callout["summary"]
        .as_str()
        .unwrap()
        .contains("usage limit on faux/faux (plan pro, resets in ~2h10m) — continuing on anthropic_oauth/opus"));
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::AssistantTextFinalized { text } if text == "from the fallback"
    )));
}

/// mu-049: each route is used once; a cap on the last route (or with no
/// chain at all) ends the ask exactly as an error does, with the cap
/// recorded either way.
#[tokio::test]
async fn mu_049_an_exhausted_chain_surfaces_the_cap_as_an_error() {
    let capped = MockProvider::new(vec![vec![ProviderEvent::UsageLimit(usage_limit(
        "pro", 60,
    ))]]);
    let also_capped = MockProvider::new(vec![vec![ProviderEvent::UsageLimit(usage_limit(
        "plus", 120,
    ))]]);
    let config = AgentConfig {
        fallback_routes: vec![fallback_route(also_capped, "openai_codex", "other")],
        ..AgentConfig::default()
    };
    let (loop_, events_rx) = spawn_loop(capped, vec![], config);
    loop_
        .send(AgentInput::UserMessage(user_msg("hello"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let _outcome = loop_.join().await;
    let events = events_handle.await.expect("events drain");
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, AgentEvent::ProviderUsageLimit { .. }))
            .count(),
        2,
        "both caps recorded"
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, AgentEvent::ProviderSwitched { .. }))
            .count(),
        1,
        "one switch: the chain has one route"
    );
    let err = events
        .iter()
        .find_map(|e| match e {
            AgentEvent::Error { message } => Some(message.clone()),
            _ => None,
        })
        .expect("the second cap ends the ask");
    assert!(err.contains("plan plus"), "{err}");
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::Done {
            stop_reason: StopReason::Error,
            ..
        }
    )));

    // no chain at all: the cap is the error, and still recorded
    let capped = MockProvider::new(vec![vec![ProviderEvent::UsageLimit(usage_limit(
        "pro", 60,
    ))]]);
    let (loop_, events_rx) = spawn_loop(capped, vec![], AgentConfig::default());
    loop_
        .send(AgentInput::UserMessage(user_msg("hello"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let _outcome = loop_.join().await;
    let events = events_handle.await.expect("events drain");
    assert!(events
        .iter()
        .any(|e| matches!(e, AgentEvent::ProviderUsageLimit { .. })));
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::Error { message } if message.contains("plan pro")
    )));
}

/// mu-049: a driver input that arrived while the capped call was in
/// flight is not lost across the switch — it rides into the re-issued
/// call's buffer and lands after the fallback's answer, exactly where it
/// would have landed without the cap (mu-htbz0's preservation rule).
#[tokio::test]
async fn mu_049_inputs_buffered_during_the_capped_call_ride_into_the_retry() {
    let (capped, gate_tx) = MockProvider::gated_first(
        vec![ProviderEvent::UsageLimit(usage_limit("pro", 60))],
        vec![],
    );
    let fallback = MockProvider::new(vec![
        vec![ProviderEvent::Done(assistant_text("first answer"))],
        vec![ProviderEvent::Done(assistant_text("second answer"))],
    ]);
    let config = AgentConfig {
        fallback_routes: vec![fallback_route(fallback, "anthropic_oauth", "opus")],
        ..AgentConfig::default()
    };
    let (loop_, events_rx) = spawn_loop(capped, vec![], config);
    loop_
        .send(AgentInput::UserMessage(user_msg("one"), None, None))
        .await
        .expect("send");
    tokio::time::sleep(Duration::from_millis(20)).await;
    // arrives while the (gated) capped call is streaming
    loop_
        .send(AgentInput::UserMessage(user_msg("two"), None, None))
        .await
        .expect("send follow-up");
    tokio::time::sleep(Duration::from_millis(20)).await;
    let _ = gate_tx.send(());
    let events_handle = tokio::spawn(collect_events(events_rx));
    let _outcome = loop_.join().await;
    let events = events_handle.await.expect("events drain");
    let answers: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::MessageEnd {
                message: AgentMessage::Assistant(m),
            } => m.content.iter().find_map(|c| match c {
                ContentBlock::Text { text } => Some(text.to_string()),
                _ => None,
            }),
            _ => None,
        })
        .collect();
    assert_eq!(
        answers,
        vec!["first answer", "second answer"],
        "{answers:?}"
    );
    let dones = events
        .iter()
        .filter(|e| matches!(e, AgentEvent::Done { .. }))
        .count();
    assert_eq!(dones, 2, "two asks, both answered on the fallback");
}

/// mu-049: a continuation passes the routes that capped in its
/// predecessor; they are skipped, so a resume never walks back onto a lane
/// that already ran out of tokens — the cap goes straight to the next
/// rank that has not.
#[tokio::test]
async fn mu_049_routes_that_capped_in_the_predecessor_are_skipped() {
    let capped = MockProvider::new(vec![vec![ProviderEvent::UsageLimit(usage_limit(
        "pro", 60,
    ))]]);
    let used = MockProvider::new(vec![vec![ProviderEvent::Done(assistant_text("never"))]]);
    let fresh = MockProvider::new(vec![vec![ProviderEvent::Done(assistant_text(
        "from fresh",
    ))]]);
    let config = AgentConfig {
        fallback_routes: vec![
            fallback_route(used, "anthropic_oauth", "opus"),
            fallback_route(fresh, "openrouter", "glm"),
        ],
        capped_routes: vec![(Arc::from("anthropic_oauth"), Arc::from("opus"))],
        ..AgentConfig::default()
    };
    let (loop_, events_rx) = spawn_loop(capped, vec![], config);
    loop_
        .send(AgentInput::UserMessage(user_msg("hello"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let _outcome = loop_.join().await;
    let events = events_handle.await.expect("events drain");
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::ProviderSwitched { new_model, .. } if new_model.as_ref() == "glm"
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::AssistantTextFinalized { text } if text == "from fresh"
    )));
}

/// mu-049: a follow-up carried into the re-issued call is not orphaned
/// when that call is refused before dispatch — here by the turn cap,
/// which the capped call already consumed: the follow-up opens the next
/// ask instead of vanishing.
#[tokio::test]
async fn mu_049_a_carried_input_survives_a_pre_dispatch_exit_of_the_retry() {
    let (capped, gate_tx) = MockProvider::gated_first(
        vec![ProviderEvent::UsageLimit(usage_limit("pro", 60))],
        vec![],
    );
    let fallback = MockProvider::new(vec![vec![ProviderEvent::Done(assistant_text(
        "answer to two",
    ))]]);
    let config = AgentConfig {
        max_turns: Some(1),
        fallback_routes: vec![fallback_route(fallback, "anthropic_oauth", "opus")],
        ..AgentConfig::default()
    };
    let (loop_, events_rx) = spawn_loop(capped, vec![], config);
    loop_
        .send(AgentInput::UserMessage(user_msg("one"), None, None))
        .await
        .expect("send");
    tokio::time::sleep(Duration::from_millis(20)).await;
    loop_
        .send(AgentInput::UserMessage(user_msg("two"), None, None))
        .await
        .expect("send follow-up");
    tokio::time::sleep(Duration::from_millis(20)).await;
    let _ = gate_tx.send(());
    let events_handle = tokio::spawn(collect_events(events_rx));
    let _outcome = loop_.join().await;
    let events = events_handle.await.expect("events drain");
    let dones: Vec<StopReason> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::Done { stop_reason, .. } => Some(*stop_reason),
            _ => None,
        })
        .collect();
    assert_eq!(
        dones,
        vec![StopReason::IterationCap, StopReason::EndTurn],
        "the retry hit the cap; the carried follow-up still ran as the next ask"
    );
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::AssistantTextFinalized { text } if text == "answer to two"
    )));
}

/// mu-049: a route named twice in the chain is one route (the first
/// mention wins), so a chain [A, A, B] goes A → B, never A → A.
#[tokio::test]
async fn mu_049_a_route_named_twice_is_one_route() {
    let capped = MockProvider::new(vec![vec![ProviderEvent::UsageLimit(usage_limit(
        "pro", 60,
    ))]]);
    let a1 = MockProvider::new(vec![vec![ProviderEvent::UsageLimit(usage_limit(
        "pro", 60,
    ))]]);
    let a2 = MockProvider::new(vec![vec![ProviderEvent::UsageLimit(usage_limit(
        "pro", 60,
    ))]]);
    let b = MockProvider::new(vec![vec![ProviderEvent::Done(assistant_text("from b"))]]);
    let config = AgentConfig {
        fallback_routes: vec![
            fallback_route(a1, "openai_codex", "a"),
            fallback_route(a2, "openai_codex", "a"),
            fallback_route(b, "openrouter", "b"),
        ],
        ..AgentConfig::default()
    };
    let (loop_, events_rx) = spawn_loop(capped, vec![], config);
    loop_
        .send(AgentInput::UserMessage(user_msg("hello"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let _outcome = loop_.join().await;
    let events = events_handle.await.expect("events drain");
    let switched: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::ProviderSwitched { new_model, .. } => Some(new_model.to_string()),
            _ => None,
        })
        .collect();
    assert_eq!(switched, vec!["a", "b"], "a once, then b");
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::AssistantTextFinalized { text } if text == "from b"
    )));
}

/// mu-049: a cap that arrives after the call already streamed output the
/// client saw is not answered by a fallback (a re-issue would repeat the
/// output): the cap is recorded, the ask ends with the error, and the
/// route is kept for a later, clean cap.
#[tokio::test]
async fn mu_049_a_cap_after_streamed_output_ends_the_ask_and_keeps_the_route() {
    let capped = MockProvider::new(vec![
        vec![
            ProviderEvent::TextDelta("partial".into()),
            ProviderEvent::UsageLimit(usage_limit("pro", 60)),
        ],
        vec![ProviderEvent::UsageLimit(usage_limit("pro", 60))],
    ]);
    let fallback = MockProvider::new(vec![vec![ProviderEvent::Done(assistant_text(
        "from fallback",
    ))]]);
    let config = AgentConfig {
        fallback_routes: vec![fallback_route(fallback, "anthropic_oauth", "opus")],
        ..AgentConfig::default()
    };
    let (loop_, mut events_rx) = spawn_loop(capped, vec![], config);
    loop_
        .send(AgentInput::UserMessage(user_msg("one"), None, None))
        .await
        .expect("send");
    let mut events = Vec::new();
    loop {
        let event = timeout(Duration::from_secs(5), events_rx.recv())
            .await
            .expect("timed out waiting for ask one")
            .expect("channel closed");
        let done = matches!(event, AgentEvent::Done { .. });
        events.push(event);
        if done {
            break;
        }
    }
    assert!(events
        .iter()
        .any(|e| matches!(e, AgentEvent::ProviderUsageLimit { .. })));
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AgentEvent::ProviderSwitched { .. })),
        "no switch after streamed output"
    );
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::Done {
            stop_reason: StopReason::Error,
            ..
        }
    )));
    // the route was kept: a clean cap on the next ask uses it
    loop_
        .send(AgentInput::UserMessage(user_msg("two"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let _outcome = loop_.join().await;
    let rest = events_handle.await.expect("events drain");
    assert!(rest.iter().any(|e| matches!(
        e,
        AgentEvent::AssistantTextFinalized { text } if text == "from fallback"
    )));
}

/// mu-049 × mu-048: under an armed spend ceiling an IN-STREAM cap came
/// from an accepted request that returned no usage — unknown money: the
/// meter locks (durable `SpendUnaccounted`), no fallback is taken (its
/// call would be refused at preflight anyway), and the cap ends the ask.
/// A REQUEST-TIME cap (the 429 body) is a rejection the server stated:
/// no bill, no lock, and the fallback proceeds.
#[tokio::test]
async fn mu_049_under_a_ceiling_an_accepted_cap_locks_the_meter_and_a_rejected_one_falls_back() {
    let ceiling = || {
        Some(crate::spend::SpendMeter::new(
            crate::spend::SpendCeiling::new(1.0, crate::spend::SpendLanes::Billed).unwrap(),
        ))
    };
    // in-stream: accepted, then capped
    let capped = MockProvider::new(vec![vec![ProviderEvent::UsageLimit(usage_limit(
        "pro", 60,
    ))]]);
    let fallback = MockProvider::new(vec![vec![ProviderEvent::Done(assistant_text("never"))]]);
    let config = AgentConfig {
        spend_meter: ceiling(),
        rate_cards: Some(spend_fixture_catalog(true)),
        fallback_routes: vec![fallback_route(fallback, "anthropic_oauth", "opus")],
        ..AgentConfig::default()
    };
    let (loop_, events_rx) = spawn_loop(capped, vec![], config);
    loop_
        .send(AgentInput::UserMessage(user_msg("hello"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let _outcome = loop_.join().await;
    let events = events_handle.await.expect("events drain");
    assert!(events
        .iter()
        .any(|e| matches!(e, AgentEvent::SpendUnaccounted { calls: 1 })));
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AgentEvent::ProviderSwitched { .. })),
        "no fallback once the meter is locked"
    );
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::Done {
            stop_reason: StopReason::Error,
            ..
        }
    )));

    // request-time: rejected, never accepted
    let rejected = MockProvider::start_usage_limit(usage_limit("pro", 60));
    let fallback = MockProvider::new(vec![vec![ProviderEvent::Done({
        let mut m = assistant_text("from the fallback");
        m.usage = Some(crate::agent::Usage {
            input_tokens: 1_000,
            output_tokens: 0,
            ..Default::default()
        });
        m
    })]]);
    let config = AgentConfig {
        spend_meter: ceiling(),
        rate_cards: Some(spend_fixture_catalog(true)),
        // the fallback must be meterable too, and a different route from the
        // one that capped (a rank equal to the route in force is never the
        // next one): the fixture catalog prices faux-b for it
        fallback_routes: vec![fallback_route(fallback, "faux", "faux-b")],
        ..AgentConfig::default()
    };
    let (loop_, events_rx) = spawn_loop(rejected, vec![], config);
    loop_
        .send(AgentInput::UserMessage(user_msg("hello"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let _outcome = loop_.join().await;
    let events = events_handle.await.expect("events drain");
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AgentEvent::SpendUnaccounted { .. })),
        "a rejection is not a bill"
    );
    assert!(events
        .iter()
        .any(|e| matches!(e, AgentEvent::ProviderSwitched { .. })));
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::AssistantTextFinalized { text } if text == "from the fallback"
    )));
}

/// B-4: cancel during a long stream returns Outcome::Cancelled promptly.
#[tokio::test]
async fn b4_cancel_during_stream() {
    let provider = MockProvider::pending();
    let (loop_, events_rx) = spawn_loop(provider, vec![], AgentConfig::default());

    loop_
        .send(AgentInput::UserMessage(user_msg("hello"), None, None))
        .await
        .expect("send user");
    // Give the loop a beat to enter the stream.
    tokio::time::sleep(Duration::from_millis(20)).await;
    loop_.send(AgentInput::Cancel).await.expect("send cancel");

    let events_handle = tokio::spawn(collect_events(events_rx));
    let outcome = timeout(Duration::from_millis(500), loop_.join())
        .await
        .expect("loop did not terminate within 500ms");
    let _events = events_handle.await.expect("events drain");

    assert_eq!(outcome, Outcome::Cancelled);
}

/// B-7: UserMessage during tool execution lands AFTER tool completion,
/// BEFORE the next TurnStart.
#[tokio::test]
async fn b7_user_message_during_tool_pushes_to_back() {
    let provider = MockProvider::new(vec![
        vec![ProviderEvent::Done(assistant_tool_call(
            "t1",
            "slow",
            json!({}),
        ))],
        vec![ProviderEvent::Done(assistant_text("done"))],
    ]);
    let tools = vec![MockTool::delayed(
        "slow",
        "tool result",
        Duration::from_millis(50),
    )];

    let (loop_, events_rx) = spawn_loop(provider, tools, AgentConfig::default());

    loop_
        .send(AgentInput::UserMessage(user_msg("first"), None, None))
        .await
        .expect("send first");
    // Wait for the tool to start, then send a UserMessage.
    tokio::time::sleep(Duration::from_millis(20)).await;
    loop_
        .send(AgentInput::UserMessage(user_msg("second"), None, None))
        .await
        .expect("send second");

    let events_handle = tokio::spawn(collect_events(events_rx));
    let outcome = loop_.join().await;
    let events = events_handle.await.expect("events drain");

    assert_eq!(outcome, Outcome::Done(StopReason::EndTurn));

    // Find the indices of key events. We assert ordering relative to each other.
    let tool_completed_idx = events
        .iter()
        .position(|e| matches!(e, AgentEvent::ToolCallCompleted { .. }))
        .expect("missing tool_call_completed");

    // The MessageStart for the "second" user message must come AFTER
    // tool_call_completed. mu-roz1e: a mid-tool interjection is INJECTED
    // into the current ask's context (wrapped as a mid-turn correction), so
    // the content is the wrapper + "second", not the bare "second".
    let second_user_idx = events
        .iter()
        .enumerate()
        .find_map(|(i, e)| match e {
            AgentEvent::MessageStart {
                message: AgentMessage::User { content },
            } if content.contains("second") => Some(i),
            _ => None,
        })
        .expect("missing MessageStart for 'second'");
    assert!(
        second_user_idx > tool_completed_idx,
        "'second' user message should appear AFTER tool_call_completed (got idx {} vs {})",
        second_user_idx,
        tool_completed_idx
    );

    // mu-roz1e: the interjection was injected mid-turn (an `interjected`
    // event fired), not deferred to a fresh ask.
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::Interjected { .. })),
        "mid-tool interjection must emit an interjected event"
    );

    // The next TurnStart after second_user_idx must be from the
    // continuation InvokeLlm (which sees both the tool result and the
    // injected interjection). That TurnStart must appear AFTER second's
    // MessageEnd.
    let second_user_end_idx = events
        .iter()
        .enumerate()
        .skip(second_user_idx)
        .find_map(|(i, e)| match e {
            AgentEvent::MessageEnd {
                message: AgentMessage::User { content },
            } if content.contains("second") => Some(i),
            _ => None,
        })
        .expect("missing MessageEnd for 'second'");

    let next_turn_start_idx = events
        .iter()
        .enumerate()
        .skip(second_user_end_idx)
        .find(|(_, e)| matches!(e, AgentEvent::TurnStart))
        .map(|(i, _)| i)
        .expect("missing TurnStart after 'second' user message");

    assert!(
        next_turn_start_idx > second_user_end_idx,
        "TurnStart for the next turn must come AFTER second user MessageEnd"
    );
}

#[tokio::test]
async fn start_autonomous_buffered_by_tools_cannot_overtake_nested_tool_continuation() {
    let (provider, records) = RecordingProvider::new(vec![
        vec![ProviderEvent::Done(assistant_tool_call(
            "t1",
            "slow",
            json!({}),
        ))],
        vec![ProviderEvent::Done(assistant_tool_call(
            "t2",
            "echo",
            json!({}),
        ))],
        vec![ProviderEvent::Done(assistant_text("nested tool completed"))],
        vec![ProviderEvent::Done(assistant_text("autonomous turn"))],
    ]);
    let tools_arc: Vec<Arc<dyn Tool>> = vec![
        MockTool::delayed("slow", "slow result", Duration::from_millis(50)),
        MockTool::ok("echo", "echo result"),
    ]
    .into_iter()
    .map(|t| Arc::new(t) as Arc<dyn Tool>)
    .collect();
    let (events_tx, mut events_rx) = mpsc::channel(128);
    let approvals: PendingApprovals = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let mut cap = crate::capability::Capability::root();
    cap.autonomy = autonomy_allowed(10);
    let capability: SessionCapability = Arc::new(Mutex::new(cap));
    let loop_ = loop_with(
        provider as Arc<dyn Provider>,
        Arc::from("faux"),
        Arc::from("faux"),
        tools_arc,
        AgentConfig::default(),
        events_tx,
        approvals,
        capability,
    );

    loop_
        .send(AgentInput::UserMessage(user_msg("start"), None, None))
        .await
        .expect("send first ask");

    let mut observed = Vec::new();
    loop {
        let event = timeout(Duration::from_millis(500), events_rx.recv())
            .await
            .expect("timed out waiting for slow tool start")
            .expect("event channel closed before slow tool start");
        let slow_started = matches!(
            event,
            AgentEvent::ToolCallStarted {
                ref tool_call_id,
                ..
            } if tool_call_id == "t1"
        );
        observed.push(event);
        if slow_started {
            break;
        }
    }

    loop_
        .send(AgentInput::StartAutonomous {
            goal: "autonomous goal".into(),
            options: AutonomyOptions::default(),
        })
        .await
        .expect("send start_autonomous while tools run");

    let mut nested_completed_idx = None;
    loop {
        let event = timeout(Duration::from_millis(1000), events_rx.recv())
            .await
            .expect("timed out waiting for autonomous transition")
            .expect("event channel closed");
        let nested_completed = matches!(
            event,
            AgentEvent::MessageEnd {
                message: AgentMessage::Assistant(ref msg)
            } if msg.content.iter().any(|c| matches!(
                c,
                ContentBlock::Text { text } if text.as_ref() == "nested tool completed"
            ))
        );
        let autonomy_started = matches!(event, AgentEvent::AutonomousIterationStarted { .. });
        observed.push(event);
        if nested_completed {
            nested_completed_idx = Some(observed.len() - 1);
        }
        if autonomy_started {
            break;
        }
    }

    let autonomy_started_idx = observed
        .iter()
        .position(|event| matches!(event, AgentEvent::AutonomousIterationStarted { .. }))
        .expect("autonomous iteration did not start");
    assert!(
        nested_completed_idx.expect("nested tool continuation did not complete")
            < autonomy_started_idx,
        "autonomy started before the active tool chain completed"
    );

    loop_.send(AgentInput::Cancel).await.expect("cancel loop");
    let _ = loop_.join().await;

    let records = records.lock().expect("records mutex").clone();
    assert!(
        records.len() >= 3,
        "expected at least three provider calls, got {records:?}"
    );
    assert!(
        records[1].messages.iter().any(|m| matches!(
            m,
            AgentMessage::ToolResult { call_id, is_error: false, .. } if call_id == "t1"
        )) || records[1]
            .all_span_ids
            .iter()
            .any(|id| id == "msg-2-tool-result:t1"),
        "second provider invocation must include ToolResult for assistant call t1: {:?}",
        records[1]
    );
    assert!(
        records[2].messages.iter().any(|m| matches!(
            m,
            AgentMessage::ToolResult { call_id, is_error: false, .. } if call_id == "t2"
        )) || records[2]
            .all_span_ids
            .iter()
            .any(|id| id == "msg-4-tool-result:t2"),
        "third provider invocation must include ToolResult for nested assistant call t2 before autonomous work can invoke provider: {:?}",
        records[2]
    );
    assert!(
        !records[2].messages.iter().any(|m| matches!(
            m,
            AgentMessage::User { content } if content.contains("autonomous goal")
        )) && !records[2]
            .provider_contents
            .iter()
            .any(|content| content.contains("autonomous goal")),
        "start_autonomous goal must not overtake nested tool continuation: {:?}",
        records[2]
    );
}

/// Cancelling while an assistant tool call is in flight must leave the
/// conversation structurally valid for the next provider call: every tool_call
/// in the assistant message needs a matching ToolResult, even if that result is
/// a runtime-generated cancellation tombstone. This is the shape OpenAI/Codex
/// enforces with "No tool output found for function call ...".
#[tokio::test]
async fn cancel_outstanding_during_tool_tombstones_call_for_next_turn() {
    let (provider, records) = RecordingProvider::new(vec![
        vec![ProviderEvent::Done(assistant_tool_call(
            "t1",
            "slow",
            json!({}),
        ))],
        vec![
            ProviderEvent::TextDelta("after cancel".into()),
            ProviderEvent::Done(assistant_text("after cancel")),
        ],
    ]);
    let tools_arc: Vec<Arc<dyn Tool>> = vec![MockTool::delayed(
        "slow",
        "tool result that should not land",
        Duration::from_secs(5),
    )]
    .into_iter()
    .map(|t| Arc::new(t) as Arc<dyn Tool>)
    .collect();
    let (events_tx, mut events_rx) = mpsc::channel(64);
    let approvals: PendingApprovals = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let capability: SessionCapability = Arc::new(Mutex::new(crate::capability::Capability::root()));
    let loop_ = loop_with(
        provider as Arc<dyn Provider>,
        Arc::from("faux"),
        Arc::from("faux"),
        tools_arc,
        AgentConfig::default(),
        events_tx,
        approvals,
        capability,
    );

    loop_
        .send(AgentInput::UserMessage(
            user_msg("start slow tool"),
            None,
            None,
        ))
        .await
        .expect("send first ask");

    let mut events = Vec::new();
    loop {
        let event = timeout(Duration::from_millis(500), events_rx.recv())
            .await
            .expect("timed out waiting for tool start")
            .expect("event channel closed before tool start");
        let saw_tool_start = matches!(
            &event,
            AgentEvent::ToolCallStarted { tool_call_id, .. } if tool_call_id == "t1"
        );
        events.push(event);
        if saw_tool_start {
            break;
        }
    }

    loop_
        .send(AgentInput::CancelOutstanding {
            reason: "operator changed direction".into(),
        })
        .await
        .expect("send cancel_outstanding");

    loop {
        let event = timeout(Duration::from_millis(500), events_rx.recv())
            .await
            .expect("timed out waiting for aborted done")
            .expect("event channel closed before aborted done");
        let saw_aborted_done = matches!(
            &event,
            AgentEvent::Done {
                stop_reason: StopReason::Aborted,
                ..
            }
        );
        events.push(event);
        if saw_aborted_done {
            break;
        }
    }

    loop_
        .send(AgentInput::UserMessage(
            user_msg("continue after cancel"),
            None,
            None,
        ))
        .await
        .expect("send follow-up ask");

    let events_handle = tokio::spawn(collect_events(events_rx));
    let outcome = loop_.join().await;
    events.extend(events_handle.await.expect("events drain"));

    assert_eq!(outcome, Outcome::Done(StopReason::EndTurn));

    let tool_completed_idx = events
        .iter()
        .position(|e| {
            matches!(
                e,
                AgentEvent::ToolCallCompleted {
                    tool_call_id,
                    content,
                    is_error: true,
                } if tool_call_id == "t1"
                    && content.contains("session.cancel_outstanding")
                    && content.contains("operator changed direction")
            )
        })
        .expect("cancelled tool call should be completed with an error tombstone");
    let aborted_done_idx = events
        .iter()
        .position(|e| {
            matches!(
                e,
                AgentEvent::Done {
                    stop_reason: StopReason::Aborted,
                    ..
                }
            )
        })
        .expect("missing aborted Done");
    assert!(
        tool_completed_idx < aborted_done_idx,
        "tool cancellation tombstone must land before the aborted Done"
    );

    let dones: Vec<StopReason> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::Done { stop_reason, .. } => Some(*stop_reason),
            _ => None,
        })
        .collect();
    assert_eq!(dones, vec![StopReason::Aborted, StopReason::EndTurn]);

    let records = records.lock().expect("records mutex").clone();
    assert_eq!(
        records.len(),
        2,
        "cancel should not auto-continue the aborted ask"
    );
    assert_eq!(
        records[1].message_count, 5,
        "follow-up provider call must include user + assistant(tool_call) + cancelled tool_result + next user"
    );
    assert_eq!(
        records[1].first_span_ids,
        vec![
            "tool-schema:slow",
            "msg-0-user",
            "msg-1-assistant",
            "msg-2-tool-result:t1",
            "msg-3-user",
        ],
    );
}

// ============================================================================
// Pure-planner tests
// ============================================================================
//
// These hit the queue-mediated logic without spawning anything.
/// mu-wf5w: a follow-up user message buffered during the FINAL
/// (no-tool-call) provider stream must not suppress the completed
/// ask's `done` terminus. Pre-fix, plan_post_invoke_llm skipped
/// MaybeFinish when buffered UMs existed, so the first ask emitted no
/// Done at all (verified in the wild, session 1a7812f064510d91: the
/// client's live block never committed and the whole turn was lost
/// from scrollback) — and started_at / turn_count / aggregated_usage
/// leaked into the follow-up ask's Done.
#[tokio::test]
async fn wf5w_buffered_um_does_not_suppress_done() {
    let (provider, gate) = MockProvider::gated_first(
        vec![
            ProviderEvent::TextDelta("first".into()),
            ProviderEvent::Done(assistant_text("first")),
        ],
        vec![vec![
            ProviderEvent::TextDelta("second".into()),
            ProviderEvent::Done(assistant_text("second")),
        ]],
    );
    let (loop_, events_rx) = spawn_loop(provider, vec![], AgentConfig::default());

    loop_
        .send(AgentInput::UserMessage(user_msg("ask one"), None, None))
        .await
        .expect("send 1");
    // Let the loop enter the (gated) provider stream, then race the
    // follow-up in: it lands in handle_invoke_llm's `buffered`.
    tokio::time::sleep(Duration::from_millis(20)).await;
    loop_
        .send(AgentInput::UserMessage(user_msg("ask two"), None, None))
        .await
        .expect("send 2");
    tokio::time::sleep(Duration::from_millis(20)).await;
    let _ = gate.send(());

    let events_handle = tokio::spawn(collect_events(events_rx));
    let _outcome = loop_.join().await;
    let events = events_handle.await.expect("events drain");

    let dones: Vec<(StopReason, u32)> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::Done {
                stop_reason,
                turn_count,
                ..
            } => Some((*stop_reason, *turn_count)),
            _ => None,
        })
        .collect();
    assert_eq!(
        dones.len(),
        2,
        "each ask must emit its own done terminus; got {dones:?}"
    );
    assert_eq!(dones[0], (StopReason::EndTurn, 1));
    // Per-ask state reset: the second ask's Done must not inherit the
    // first ask's turn_count.
    assert_eq!(dones[1], (StopReason::EndTurn, 1));

    // Ordering: ask one's done precedes ask two's user message_start.
    let kinds: Vec<&str> = events.iter().map(kind).collect();
    let first_done = kinds
        .iter()
        .position(|k| *k == "done")
        .expect("no done event");
    let second_user_start = events
        .iter()
        .enumerate()
        .filter(|(_, e)| {
            matches!(
                e,
                AgentEvent::MessageStart {
                    message: AgentMessage::User { .. }
                }
            )
        })
        .nth(1)
        .map(|(i, _)| i)
        .expect("no second user message_start");
    assert!(
        first_done < second_user_start,
        "done must precede the follow-up ask's message_start; kinds={kinds:?}"
    );
}

/// mu-roz1e: an operator interjection that arrives at a turn boundary (between
/// tool-call iterations) DURING an active response is injected into the
/// current ask's context — the model sees it on the next iteration — instead
/// of being deferred to a fresh ask. Pre-fix, the interjection became a
/// separate ask (its own `Done` terminus) and the agent had already gone down
/// the wrong path.
///
/// Scenario: ask one → tool call (delayed) → interjection arrives while the
/// tool runs (buffered) → tool completes → interjection injected → second
/// provider call (the model "sees" the steer) → text answer. The whole thing
/// is ONE ask: a single `Done` terminus, and the interjection's message lands
/// in context BEFORE the second provider call.
#[tokio::test]
async fn roz1e_mid_tool_interjection_injected_into_current_ask() {
    let provider = MockProvider::new(vec![
        // Turn 1: the model issues a tool call.
        vec![ProviderEvent::Done(assistant_tool_msg("t1", "echo"))],
        // Turn 2: after the tool + the injected interjection, the model
        // answers with text (it "saw" the steer).
        vec![
            ProviderEvent::TextDelta("steered".into()),
            ProviderEvent::Done(assistant_text("steered")),
        ],
    ]);
    // A delayed tool so the interjection can land while it runs (buffered
    // during ExecuteTools' input drain).
    let tools = vec![MockTool::delayed(
        "echo",
        "echoed",
        Duration::from_millis(120),
    )];

    let (loop_, events_rx) = spawn_loop(provider, tools, AgentConfig::default());

    loop_
        .send(AgentInput::UserMessage(
            user_msg("do the thing"),
            None,
            None,
        ))
        .await
        .expect("send ask");
    // Let the loop enter the tool execution, then race the interjection in:
    // it lands in handle_execute_tools' `buffered`.
    tokio::time::sleep(Duration::from_millis(30)).await;
    loop_
        .send(AgentInput::UserMessage(
            user_msg("actually, steer left"),
            None,
            None,
        ))
        .await
        .expect("send interjection");

    let events_handle = tokio::spawn(collect_events(events_rx));
    let outcome = loop_.join().await;
    let events = events_handle.await.expect("events drain");

    assert_eq!(outcome, Outcome::Done(StopReason::EndTurn));

    let kinds: Vec<&str> = events.iter().map(kind).collect();

    // ONE ask: exactly one `done` terminus (the interjection did NOT start a
    // fresh ask with its own Done).
    let done_count = kinds.iter().filter(|k| **k == "done").count();
    assert_eq!(done_count, 1, "one ask, one done; kinds={kinds:?}");

    // The interjection was injected: an `interjected` event fired.
    assert!(
        kinds.iter().any(|k| *k == "interjected"),
        "interjection must emit an interjected event; kinds={kinds:?}"
    );

    // Ordering: the interjection's message_start lands AFTER the tool result
    // (turn_end of turn 1) and BEFORE the second provider call (turn_start of
    // turn 2) — i.e. it is in context for the model's next iteration.
    let turn_ends: Vec<usize> = kinds
        .iter()
        .enumerate()
        .filter(|(_, k)| **k == "turn_end")
        .map(|(i, _)| i)
        .collect();
    assert!(turn_ends.len() >= 2, "two turns expected; kinds={kinds:?}");
    let first_turn_end = turn_ends[0];
    let second_turn_start = kinds
        .iter()
        .enumerate()
        .filter(|(_, k)| **k == "turn_start")
        .nth(1)
        .map(|(i, _)| i)
        .expect("no second turn_start");
    let interjected_idx = kinds
        .iter()
        .position(|k| *k == "interjected")
        .expect("no interjected event");
    assert!(
        first_turn_end < interjected_idx && interjected_idx < second_turn_start,
        "interjection must land between turn 1's end and turn 2's start; \
         first_turn_end={first_turn_end} interjected={interjected_idx} \
         second_turn_start={second_turn_start} kinds={kinds:?}"
    );
}

/// mu-loop-buffered-switchprovider-drop-425f: a provider switch sent while an
/// LLM stream is in progress is buffered by handle_invoke_llm. It must still be
/// applied after the current ask terminates, before a buffered follow-up ask
/// invokes the model. Pre-fix, the queued Action::External(SwitchProvider) arm
/// was a no-op, so the follow-up ran against the old provider (or errored if the
/// old mock had no scripted response).
#[tokio::test]
async fn switch_provider_buffered_during_stream_applies_before_next_ask() {
    let (initial_provider, gate) = MockProvider::gated_first(
        vec![
            ProviderEvent::TextDelta("first".into()),
            ProviderEvent::Done(assistant_text("first")),
        ],
        vec![],
    );
    let switched_provider: Arc<dyn Provider> = Arc::new(MockProvider::new(vec![vec![
        ProviderEvent::TextDelta("second-from-switched".into()),
        ProviderEvent::Done(assistant_text("second-from-switched")),
    ]]));
    let (loop_, events_rx) = spawn_loop(initial_provider, vec![], AgentConfig::default());

    loop_
        .send(AgentInput::UserMessage(user_msg("ask one"), None, None))
        .await
        .expect("send first ask");
    tokio::time::sleep(Duration::from_millis(20)).await;
    loop_
        .send(AgentInput::SwitchProvider {
            provider: switched_provider,
            provider_kind: Arc::from("switched"),
            model: Arc::from("switched-model"),
            max_output_tokens: 0,
            context_soft_limit: 0,
            context_hard_limit: 0,
        })
        .await
        .expect("send switch while stream is active");
    loop_
        .send(AgentInput::UserMessage(user_msg("ask two"), None, None))
        .await
        .expect("send second ask");
    tokio::time::sleep(Duration::from_millis(20)).await;
    let _ = gate.send(());

    let events_handle = tokio::spawn(collect_events(events_rx));
    let outcome = loop_.join().await;
    let events = events_handle.await.expect("events drain");

    assert_eq!(outcome, Outcome::Done(StopReason::EndTurn));
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::ProviderSwitched { new_provider_kind, new_model, .. }
            if new_provider_kind.as_ref() == "switched"
                && new_model.as_ref() == "switched-model"
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::TextDelta { delta } if delta == "second-from-switched"
    )));
}

/// mu-2e0h: tool results pass through the tier-1 ingestion filter at
/// the execute_tools seam — the SAME filtered content reaches the
/// ToolCallCompleted event (log + wire) and the ToolResult message
/// (provider context). A spammy result collapses; a tool that
/// declares verbatim_result bypasses the filter entirely.
#[tokio::test]
async fn mu_2e0h_tool_result_filter_applies_unless_verbatim() {
    let spammy = "spam\nspam\nspam\nspam\ndone";
    for (verbatim, expected) in [
        (false, "spam\n[line repeated 3 more times]\ndone"),
        (true, spammy),
    ] {
        let provider = MockProvider::new(vec![
            vec![ProviderEvent::Done(assistant_tool_call(
                "t1",
                "echo",
                json!({}),
            ))],
            vec![
                ProviderEvent::TextDelta("ok".into()),
                ProviderEvent::Done(assistant_text("ok")),
            ],
        ]);
        let tool = if verbatim {
            MockTool::ok("echo", spammy).with_verbatim_result()
        } else {
            MockTool::ok("echo", spammy)
        };
        let (loop_, events_rx) = spawn_loop(provider, vec![tool], AgentConfig::default());
        loop_
            .send(AgentInput::UserMessage(user_msg("go"), None, None))
            .await
            .expect("send");
        let events_handle = tokio::spawn(collect_events(events_rx));
        let _ = loop_.join().await;
        let events = events_handle.await.expect("events drain");

        let event_content = events
            .iter()
            .find_map(|e| match e {
                AgentEvent::ToolCallCompleted { content, .. } => Some(content.clone()),
                _ => None,
            })
            .expect("no ToolCallCompleted");
        assert_eq!(event_content, expected, "verbatim={verbatim} (event)");

        let msg_content = events.iter().find_map(|e| match e {
            AgentEvent::MessageEnd {
                message: AgentMessage::ToolResult { content, .. },
            } => Some(content.clone()),
            _ => None,
        });
        // ToolResult messages may not surface via MessageEnd; the
        // event is the log of record. When present, it must match.
        if let Some(m) = msg_content {
            assert_eq!(m, expected, "verbatim={verbatim} (message)");
        }
    }
}

// Behavior tests (B-1..B-7 above) cover the integrated flow with
// mock providers/tools. These complement by hitting the planning
// logic directly with edge-case inputs.

fn assistant_text_msg(text: &str) -> AssistantMessage {
    AssistantMessage {
        content: vec![ContentBlock::Text { text: text.into() }],
        stop_reason: StopReason::EndTurn,
        usage: None,
    }
}

fn assistant_tool_msg(id: &str, name: &str) -> AssistantMessage {
    use crate::agent::ToolArgs;
    AssistantMessage {
        content: vec![ContentBlock::ToolCall(ToolCall {
            id: id.to_owned(),
            name: name.to_owned(),
            arguments: ToolArgs::new(serde_json::json!({})).unwrap(),
        })],
        stop_reason: StopReason::ToolUse,
        usage: None,
    }
}

#[test]
fn plan_post_invoke_llm_text_only_no_buffered() {
    let plan = plan_post_invoke_llm(&assistant_text_msg("done"), vec![], 0);
    assert!(plan.emit_turn_end);
    assert_eq!(plan.actions.len(), 1);
    assert!(matches!(plan.actions[0], Action::MaybeFinish));
}

#[test]
fn plan_post_invoke_llm_text_only_with_buffered() {
    let buffered = vec![AgentInput::UserMessage(user_msg("more"), None, None)];
    let plan = plan_post_invoke_llm(&assistant_text_msg("ok"), buffered, 0);
    // mu-wf5w: MaybeFinish comes FIRST so the completed ask emits its
    // `done` terminus before the buffered UM starts the next ask. The
    // pre-fix shape (External only, no MaybeFinish) suppressed the
    // terminus entirely — the client's live block never committed and
    // the whole turn was lost from scrollback.
    assert!(plan.emit_turn_end);
    assert_eq!(plan.actions.len(), 2);
    assert!(matches!(plan.actions[0], Action::MaybeFinish));
    assert!(matches!(
        plan.actions[1],
        Action::External(AgentInput::UserMessage(..))
    ));
}

#[test]
fn plan_post_invoke_llm_with_tools_no_buffered() {
    let plan = plan_post_invoke_llm(&assistant_tool_msg("t1", "echo"), vec![], 0);
    // TurnEnd defers until ExecuteTools completes.
    assert!(!plan.emit_turn_end);
    assert_eq!(plan.actions.len(), 1);
    match &plan.actions[0] {
        Action::ExecuteTools(calls) => {
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].id, "t1");
            assert_eq!(calls[0].name, "echo");
        }
        other => panic!("expected ExecuteTools, got {other:?}"),
    }
}

#[test]
fn plan_post_invoke_llm_with_tools_and_buffered() {
    // Tool calls + a buffered driver input (operator interjection that
    // arrived during the stream): ExecuteTools first, then the interjection
    // is INJECTED into the current ask's context (mu-roz1e) so the model
    // sees it on the next iteration — not deferred to a fresh ask.
    let buffered = vec![AgentInput::UserMessage(user_msg("inject"), None, None)];
    let plan = plan_post_invoke_llm(&assistant_tool_msg("t1", "echo"), buffered, 0);
    assert_eq!(plan.actions.len(), 2);
    assert!(matches!(plan.actions[0], Action::ExecuteTools(_)));
    assert!(matches!(
        plan.actions[1],
        Action::Interject(AgentInput::UserMessage(..), _)
    ));
}

#[test]
fn plan_post_execute_tools_basic() {
    let actions = plan_post_execute_tools(vec![], false, 0);
    assert_eq!(actions.len(), 1);
    assert!(matches!(actions[0], Action::InvokeLlm));
}

// ── mu-spk7: an all-ends-turn round completes the ask instead of
// re-invoking the model into the "end your turn" trap. ──

#[test]
fn plan_post_execute_tools_all_ends_turn_finishes_instead_of_reinvoking() {
    let actions = plan_post_execute_tools(vec![], true, 0);
    assert_eq!(actions.len(), 1);
    assert!(matches!(actions[0], Action::MaybeFinish));
}

#[test]
fn plan_post_execute_tools_all_ends_turn_finishes_before_buffered() {
    // Mirror of the text-only path (mu-wf5w): MaybeFinish FIRST so the
    // completed ask emits `done` before any buffered input starts the
    // next ask.
    let buffered = vec![AgentInput::UserMessage(user_msg("next"), None, None)];
    let actions = plan_post_execute_tools(buffered, true, 0);
    assert_eq!(actions.len(), 2);
    assert!(matches!(actions[0], Action::MaybeFinish));
    assert!(matches!(
        actions[1],
        Action::External(AgentInput::UserMessage(..))
    ));
    assert!(
        !actions.iter().any(|a| matches!(a, Action::InvokeLlm)),
        "an all-ends-turn round must not re-invoke the model"
    );
}

#[test]
fn plan_post_execute_tools_preserves_buffered_fifo_before_continuation() {
    // Non-driver inputs (ScheduleWakeup) keep their baseline External
    // position so their context and command tickets land before the
    // continuation. StartAutonomous has its own turn-boundary deferral
    // guard and cannot add a duplicate invocation.
    let buffered = vec![
        AgentInput::ScheduleWakeup {
            wake_at_unix_ms: 1000,
            reason: "test".into(),
        },
        AgentInput::ScheduleWakeup {
            wake_at_unix_ms: 2000,
            reason: "test2".into(),
        },
    ];
    let actions = plan_post_execute_tools(buffered, false, 0);
    assert_eq!(actions.len(), 3);
    assert!(matches!(
        actions[0],
        Action::External(AgentInput::ScheduleWakeup { .. })
    ));
    assert!(matches!(
        actions[1],
        Action::External(AgentInput::ScheduleWakeup { .. })
    ));
    assert!(matches!(actions[2], Action::InvokeLlm));
}

// ── mu-roz1e: a turn-boundary interjection is injected into the current
// ask's context (Interject) instead of deferred to a fresh ask. ──

#[test]
fn plan_post_execute_tools_interjected_user_injected_into_current_ask() {
    // A buffered UserMessage that arrived at a turn boundary during an active
    // response (interjected=true) becomes an Interject action, not an
    // External — it joins the current ask's context, and the continuation
    // InvokeLlm follows so the model sees it on the next iteration.
    let buffered = vec![AgentInput::UserMessage(user_msg("steer"), None, None)];
    let actions = plan_post_execute_tools(buffered, false, 0);
    assert_eq!(actions.len(), 2);
    assert!(matches!(
        actions[0],
        Action::Interject(AgentInput::UserMessage(..), _)
    ));
    assert!(matches!(actions[1], Action::InvokeLlm));
}

#[test]
fn plan_post_execute_tools_interjected_watch_injected() {
    // A WatchCompleted interjection is also injected (it drives the model).
    let buffered = vec![AgentInput::WatchCompleted {
        note: "CI".into(),
        summary: "passed".into(),
    }];
    let actions = plan_post_execute_tools(buffered, false, 0);
    assert_eq!(actions.len(), 2);
    assert!(matches!(
        actions[0],
        Action::Interject(AgentInput::WatchCompleted { .. }, _)
    ));
    assert!(matches!(actions[1], Action::InvokeLlm));
}

#[test]
fn plan_post_execute_tools_interjected_all_ends_turn_still_finishes() {
    // all_ends_turn wins: the ask completes (MaybeFinish) and the buffered
    // input is deferred (External) — interjection does not apply to an
    // ends-turn round (there is no continuation InvokeLlm to inject into).
    let buffered = vec![AgentInput::UserMessage(user_msg("next"), None, None)];
    let actions = plan_post_execute_tools(buffered, true, 0);
    assert_eq!(actions.len(), 2);
    assert!(matches!(actions[0], Action::MaybeFinish));
    assert!(matches!(
        actions[1],
        Action::External(AgentInput::UserMessage(..))
    ));
}

#[test]
fn should_push_invoke_llm_empty_queue_yes() {
    let q: VecDeque<Action> = VecDeque::new();
    assert!(should_push_invoke_llm(&q));
}

#[test]
fn should_push_invoke_llm_already_queued_no() {
    let mut q: VecDeque<Action> = VecDeque::new();
    q.push_back(Action::InvokeLlm);
    assert!(!should_push_invoke_llm(&q));
}

#[test]
fn should_push_invoke_llm_other_actions_yes() {
    let mut q: VecDeque<Action> = VecDeque::new();
    q.push_back(Action::MaybeFinish);
    q.push_back(Action::External(AgentInput::UserMessage(
        user_msg("x"),
        None,
        None,
    )));
    assert!(should_push_invoke_llm(&q));
}

// ============================================================================
// ToolHistory — RetryPolicy::Never enforcement backing store
// ============================================================================

#[test]
fn tool_history_empty_has_no_match() {
    let h = ToolHistory::default();
    assert!(!h.errored_match("bash", &json!({"command": "echo hi"})));
}

#[test]
fn tool_history_matches_errored_call_exactly() {
    let mut h = ToolHistory::default();
    h.record("bash".into(), json!({"command": "ls; rm /"}), true, 0);
    assert!(h.errored_match("bash", &json!({"command": "ls; rm /"})));
    // Same tool, different args — no match.
    assert!(!h.errored_match("bash", &json!({"command": "ls"})));
    // Different tool, same args — no match.
    assert!(!h.errored_match("edit", &json!({"command": "ls; rm /"})));
}

#[test]
fn tool_history_does_not_match_succeeded_calls() {
    let mut h = ToolHistory::default();
    // Successful call — not in the "should refuse retry" set.
    h.record("read".into(), json!({"path": "/etc/hosts"}), false, 0);
    assert!(!h.errored_match("read", &json!({"path": "/etc/hosts"})));
}

// ── mu-503qk: loop guard — identical-success streak ──

#[test]
fn identical_success_streak_counts_tail_repeats() {
    let mut h = ToolHistory::default();
    let args = json!({"command": "grep -n foo bar.rs"});
    for _ in 0..3 {
        h.record("bash".into(), args.clone(), false, 0);
    }
    assert_eq!(h.identical_success_streak("bash", &args), 3);
    // Different args — fresh streak.
    assert_eq!(
        h.identical_success_streak("bash", &json!({"command": "ls"})),
        0
    );
}

#[test]
fn identical_success_streak_survives_guard_refusals() {
    // The guard's own refusals record as ERRORS with the same args; they
    // must NOT reset the streak, or the guard would let the call through
    // once per few refusals instead of holding.
    let mut h = ToolHistory::default();
    let args = json!({"command": "grep -n foo bar.rs"});
    for _ in 0..3 {
        h.record("bash".into(), args.clone(), false, 0);
    }
    h.record("bash".into(), args.clone(), true, 0); // refusal
    h.record("bash".into(), args.clone(), true, 0); // refusal
    assert_eq!(h.identical_success_streak("bash", &args), 3);
}

// ── mu-rsvx7: ModelDecides bound — identical-error streak ──

#[test]
fn identical_error_streak_counts_tail_identical_errors() {
    let mut h = ToolHistory::default();
    let args = json!({"command": "timeout 3590 python3 -c 'poll()'"});
    for _ in 0..5 {
        h.record("watch".into(), args.clone(), true, 0);
    }
    assert_eq!(h.identical_error_streak("watch", &args), 5);
    // Different args — fresh streak.
    assert_eq!(
        h.identical_error_streak("watch", &json!({"command": "ls"})),
        0
    );
    // Different tool — fresh streak.
    assert_eq!(h.identical_error_streak("bash", &args), 0);
}

#[test]
fn identical_error_streak_broken_by_matching_success() {
    // A success of the SAME call proves it can work — retries after
    // that are the model's judgment again, so the streak resets.
    let mut h = ToolHistory::default();
    let args = json!({"command": "curl flaky-endpoint"});
    for _ in 0..4 {
        h.record("bash".into(), args.clone(), true, 0);
    }
    h.record("bash".into(), args.clone(), false, 0);
    h.record("bash".into(), args.clone(), true, 0);
    assert_eq!(h.identical_error_streak("bash", &args), 1);
}

#[test]
fn identical_error_streak_broken_by_different_call() {
    let mut h = ToolHistory::default();
    let args = json!({"command": "timeout 3590 python3 -c 'poll()'"});
    for _ in 0..5 {
        h.record("watch".into(), args.clone(), true, 0);
    }
    h.record("bash".into(), json!({"command": "wc -l app.rs"}), false, 0);
    assert_eq!(h.identical_error_streak("watch", &args), 0);
}

#[test]
fn identical_error_streak_held_by_own_refusals() {
    // The bound's own refusals record as errors with the same args, so
    // an armed guard stays armed until the model does something
    // different — resubmitting through refusals (observed 9x in the
    // 2026-08-28 eval, session c81509df23d47091) cannot outlast it.
    let mut h = ToolHistory::default();
    let args = json!({"command": "timeout 3590 python3 -c 'poll()'"});
    for _ in 0..5 {
        h.record("watch".into(), args.clone(), true, 0);
    }
    h.record("watch".into(), args.clone(), true, 0); // refusal
    h.record("watch".into(), args.clone(), true, 0); // refusal
    assert_eq!(h.identical_error_streak("watch", &args), 7);
}

// ── mu-hgg4v: novelty annotation — identical-result repeat counting ──

#[test]
fn identical_result_repeats_counts_matching_hashes_only() {
    let mut h = ToolHistory::default();
    let args = json!({"command": "grep -A 45 render bar.rs"});
    h.record("bash".into(), args.clone(), false, 42);
    h.record("bash".into(), args.clone(), false, 42);
    assert_eq!(h.identical_result_repeats("bash", &args, 42), 2);
    // Same call, different content — the run resets.
    assert_eq!(h.identical_result_repeats("bash", &args, 7), 0);
    // Different args — fresh.
    assert_eq!(
        h.identical_result_repeats("bash", &json!({"command": "ls"}), 42),
        0
    );
}

#[tokio::test]
async fn repeated_identical_tool_result_gets_novelty_annotation() {
    // Two identical calls returning identical content: the second
    // result must carry the repeat marker; the first must not.
    let provider = MockProvider::new(vec![
        vec![ProviderEvent::Done(assistant_tool_call(
            "t1",
            "echo",
            json!({}),
        ))],
        vec![ProviderEvent::Done(assistant_tool_call(
            "t2",
            "echo",
            json!({}),
        ))],
        vec![ProviderEvent::Done(assistant_text("done"))],
    ]);
    let tools = vec![MockTool::always_ok("echo", "same bytes every time")];
    let (loop_, events_rx) = spawn_loop(provider, tools, AgentConfig::default());

    loop_
        .send(AgentInput::UserMessage(user_msg("hello"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let _ = loop_.join().await;
    let events = events_handle.await.expect("events drain");

    let completed: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::ToolCallCompleted { content, .. } => Some(content.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(completed.len(), 2, "both tool calls complete");
    assert!(
        !completed[0].contains("[runtime note:"),
        "first result is novel — no annotation"
    );
    assert!(
        completed[1].contains("byte-identical to the previous 1 result"),
        "second identical result must carry the repeat marker, got: {}",
        completed[1]
    );
}

#[test]
fn identical_success_streak_broken_by_different_call() {
    // A materially different action ends the run: one fresh identical
    // re-run is then allowed, and the guard re-arms at the limit.
    let mut h = ToolHistory::default();
    let args = json!({"command": "grep -n foo bar.rs"});
    for _ in 0..3 {
        h.record("bash".into(), args.clone(), false, 0);
    }
    h.record("read".into(), json!({"path": "x"}), false, 0);
    assert_eq!(h.identical_success_streak("bash", &args), 0);
}

#[test]
fn tool_history_window_evicts_oldest() {
    let mut h = ToolHistory::default();
    // Fill past the window; oldest should evict.
    for i in 0..(TOOL_HISTORY_WINDOW + 3) {
        h.record(
            "bash".into(),
            json!({"command": format!("cmd{i}")}),
            true,
            0,
        );
    }
    // Window is capped.
    assert_eq!(h.entries.len(), TOOL_HISTORY_WINDOW);
    // Earliest entries dropped off — first command should not match.
    assert!(!h.errored_match("bash", &json!({"command": "cmd0"})));
    // Recent entries still there.
    let last = TOOL_HISTORY_WINDOW + 2;
    assert!(h.errored_match("bash", &json!({"command": format!("cmd{last}")})));
}

#[test]
fn tool_history_clear_empties_window() {
    let mut h = ToolHistory::default();
    h.record("bash".into(), json!({"command": "x"}), true, 0);
    assert!(h.errored_match("bash", &json!({"command": "x"})));
    h.clear();
    assert!(!h.errored_match("bash", &json!({"command": "x"})));
    assert!(h.entries.is_empty());
}

#[test]
fn tool_history_streak_counts_consecutive_errors_per_tool() {
    let mut h = ToolHistory::default();
    // Three different bash commands, all errored. The streak from
    // bash's perspective is 3, regardless of args.
    h.record("bash".into(), json!({"command": "a"}), true, 0);
    h.record("bash".into(), json!({"command": "b"}), true, 0);
    h.record("bash".into(), json!({"command": "c"}), true, 0);
    assert_eq!(h.consecutive_errors_for("bash"), 3);
    // Other tools at zero.
    assert_eq!(h.consecutive_errors_for("read"), 0);
}

#[test]
fn tool_history_streak_breaks_on_success() {
    let mut h = ToolHistory::default();
    h.record("bash".into(), json!({"command": "a"}), true, 0);
    h.record("bash".into(), json!({"command": "b"}), true, 0);
    // Success in the middle breaks the streak.
    h.record("bash".into(), json!({"command": "c"}), false, 0);
    h.record("bash".into(), json!({"command": "d"}), true, 0);
    // From the latest entry walking back: error (d), then success
    // (c) — streak is 1.
    assert_eq!(h.consecutive_errors_for("bash"), 1);
}

#[test]
fn tool_history_streak_skips_other_tools_without_breaking() {
    let mut h = ToolHistory::default();
    h.record("bash".into(), json!({"command": "a"}), true, 0);
    h.record("read".into(), json!({"path": "/x"}), false, 0); // unrelated, skipped
    h.record("bash".into(), json!({"command": "b"}), true, 0);
    // bash streak from newest: error, [skip read], error — count 2.
    assert_eq!(h.consecutive_errors_for("bash"), 2);
}

// ============================================================================
// mu-029 PermissionLevel::Ask approval flow
// ============================================================================

/// Build a MockProvider scripted to issue a single tool call then
/// stop. Useful for end-to-end Ask-flow tests.
fn mock_provider_one_tool_call(tool_name: &str, args: Value) -> MockProvider {
    use crate::agent::ToolArgs;
    let call = ToolCall {
        id: "call_under_test".to_string(),
        name: tool_name.to_string(),
        arguments: ToolArgs::new(args).unwrap(),
    };
    // First provider call: emit the tool call.
    let first_turn = vec![ProviderEvent::Done(AssistantMessage {
        content: vec![ContentBlock::ToolCall(call)],
        stop_reason: StopReason::ToolUse,
        usage: None,
    })];
    // Second provider call (after the tool result): emit text + EndTurn.
    let second_turn = vec![
        ProviderEvent::TextDelta("ok".to_string()),
        ProviderEvent::Done(AssistantMessage {
            content: vec![ContentBlock::Text { text: "ok".into() }],
            stop_reason: StopReason::EndTurn,
            usage: None,
        }),
    ];
    let mut q = VecDeque::new();
    q.push_back(MockResponse::Events(first_turn));
    q.push_back(MockResponse::Events(second_turn));
    MockProvider {
        responses: Mutex::new(q),
        truncates_over_window: false,
        calls: Default::default(),
    }
}

#[tokio::test]
async fn ask_permission_emits_input_required_and_dispatches_on_approve() {
    let provider = mock_provider_one_tool_call("gated", json!({"x": 1}));
    let tool = MockTool::ok("gated", "tool ran").with_policy(crate::agent::tool::ToolPolicy {
        permission: crate::agent::tool::PermissionLevel::Ask,
        ..Default::default()
    });
    let approvals: PendingApprovals = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let cap: SessionCapability = Arc::new(Mutex::new(crate::capability::Capability::root()));
    let (events_tx, mut events_rx) = mpsc::channel(64);
    let loop_ = loop_with(
        Arc::new(provider),
        Arc::from("faux"),
        Arc::from("faux"),
        vec![Arc::new(tool) as Arc<dyn Tool>],
        AgentConfig::default(),
        events_tx,
        approvals.clone(),
        cap,
    );
    loop_
        .send(AgentInput::UserMessage(
            user_msg("please use gated"),
            None,
            None,
        ))
        .await
        .expect("send");

    // Drain events until InputRequired arrives; capture request_id.
    let mut request_id: Option<String> = None;
    let mut tool_call_started_seen = false;
    let mut all_events: Vec<AgentEvent> = Vec::new();
    while let Some(ev) = events_rx.recv().await {
        match &ev {
            AgentEvent::ToolCallStarted { .. } => tool_call_started_seen = true,
            AgentEvent::InputRequired {
                request_id: rid, ..
            } => {
                request_id = Some(rid.clone());
                break;
            }
            _ => {}
        }
        all_events.push(ev);
    }
    let rid = request_id.expect("InputRequired event should fire for Ask policy");
    assert!(
        tool_call_started_seen,
        "ToolCallStarted should fire before InputRequired"
    );

    // Approve.
    let sender = approvals
        .lock()
        .unwrap()
        .remove(&rid)
        .expect("approvals registry should have an entry under request_id");
    sender
        .send(ApprovalDecision::Approve)
        .expect("send approve");

    // Drain the rest. Expect the prompt settled by the client, then
    // ToolCallCompleted with non-error (the mock returned "tool ran").
    let mut resolved: Option<(ApprovalDecision, crate::protocol::ApprovalResolvedBy)> = None;
    let mut got_tool_completed_ok = false;
    let mut got_done = false;
    while let Some(ev) = events_rx.recv().await {
        match ev {
            AgentEvent::InputResolved {
                request_id,
                decision,
                by,
            } => {
                assert_eq!(request_id, rid);
                assert!(!got_tool_completed_ok, "resolved before the tool ran");
                resolved = Some((decision, by));
            }
            AgentEvent::ToolCallCompleted {
                is_error, content, ..
            } => {
                got_tool_completed_ok = !is_error && content.contains("tool ran");
            }
            AgentEvent::Done { .. } => {
                got_done = true;
                break;
            }
            _ => {}
        }
    }
    assert_eq!(
        resolved,
        Some((
            ApprovalDecision::Approve,
            crate::protocol::ApprovalResolvedBy::Client
        ))
    );
    assert!(
        got_tool_completed_ok,
        "expected non-error ToolCallCompleted after approval"
    );
    assert!(got_done, "expected Done event at end");
}

/// mu-8stm.1: the approval gate must NEVER park forever. With no approver
/// responding, the bounded timeout fires and the call is denied (fail-closed)
/// with a refusal distinct from a human denial. Regression lock for the MCP
/// `code_index` wedge: unclassified -> Ask -> no solo approver -> (previously)
/// permanent hang. `start_paused` lets the runtime auto-advance past the gate
/// timeout instead of waiting it out in real time.
#[tokio::test(start_paused = true)]
async fn ask_permission_times_out_and_denies_when_no_approver() {
    let provider = mock_provider_one_tool_call("gated", json!({"x": 1}));
    let tool = MockTool::ok("gated", "tool ran").with_policy(crate::agent::tool::ToolPolicy {
        permission: crate::agent::tool::PermissionLevel::Ask,
        ..Default::default()
    });
    let approvals: PendingApprovals = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let cap: SessionCapability = Arc::new(Mutex::new(crate::capability::Capability::root()));
    let (events_tx, mut events_rx) = mpsc::channel(64);
    let loop_ = loop_with(
        Arc::new(provider),
        Arc::from("faux"),
        Arc::from("faux"),
        vec![Arc::new(tool) as Arc<dyn Tool>],
        AgentConfig::default(),
        events_tx,
        approvals.clone(),
        cap,
    );
    let wall_ms = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    };
    let sent_ms = wall_ms();
    loop_
        .send(AgentInput::UserMessage(
            user_msg("please use gated"),
            None,
            None,
        ))
        .await
        .expect("send");

    // Never respond to InputRequired. Paused-time auto-advance fires the gate
    // timeout, which must produce an ERROR ToolCallCompleted naming the
    // no-approver fail-closed deny (NOT a human denial), then Done.
    let mut input_required_seen = false;
    let mut resolved = None;
    let mut denied_no_approver = false;
    let mut got_done = false;
    while let Some(ev) = events_rx.recv().await {
        match ev {
            AgentEvent::InputRequired { expires_at_ms, .. } => {
                input_required_seen = true;
                // mu-051 P8c: the prompt says when it will be denied: the
                // bound from the moment the gate raised it.
                let bound = crate::agent::loop_::DEFAULT_APPROVAL_TIMEOUT_SECS * 1000;
                let at = expires_at_ms.expect("a bounded prompt has a deadline");
                assert!(
                    (sent_ms + bound..=wall_ms() + bound).contains(&at),
                    "deadline {at} not the bound from the raise"
                );
            }
            AgentEvent::InputResolved { decision, by, .. } => resolved = Some((decision, by)),
            AgentEvent::ToolCallCompleted {
                is_error, content, ..
            } => {
                denied_no_approver = is_error && content.contains("no approver responded");
            }
            AgentEvent::Done { .. } => {
                got_done = true;
                break;
            }
            _ => {}
        }
    }
    assert!(
        input_required_seen,
        "Ask policy should still emit InputRequired"
    );
    assert_eq!(
        resolved,
        Some((
            ApprovalDecision::Deny,
            crate::protocol::ApprovalResolvedBy::Timeout
        )),
        "the timeout is recorded as our limit firing"
    );
    assert!(
        denied_no_approver,
        "no-approver timeout must deny fail-closed with a distinct message"
    );
    assert!(
        got_done,
        "turn must complete (not hang) after the timeout deny"
    );
    assert!(
        approvals.lock().unwrap().is_empty(),
        "pending approval entry must be removed on timeout"
    );
}

/// Spawn a loop with one Ask-gated tool under `approval` and send it the
/// prompt that calls it.
async fn gated_loop(
    approval: crate::agent::loop_::ApprovalPolicy,
) -> (AgentLoop, mpsc::Receiver<AgentEvent>, PendingApprovals) {
    let provider = mock_provider_one_tool_call("gated", json!({"x": 1}));
    let tool = MockTool::ok("gated", "tool ran").with_policy(crate::agent::tool::ToolPolicy {
        permission: crate::agent::tool::PermissionLevel::Ask,
        ..Default::default()
    });
    let approvals: PendingApprovals = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let cap: SessionCapability = Arc::new(Mutex::new(crate::capability::Capability::root()));
    let (events_tx, events_rx) = mpsc::channel(64);
    let loop_ = loop_with(
        Arc::new(provider),
        Arc::from("faux"),
        Arc::from("faux"),
        vec![Arc::new(tool) as Arc<dyn Tool>],
        AgentConfig {
            approval,
            ..AgentConfig::default()
        },
        events_tx,
        approvals.clone(),
        cap,
    );
    loop_
        .send(AgentInput::UserMessage(
            user_msg("please use gated"),
            None,
            None,
        ))
        .await
        .expect("send");
    (loop_, events_rx, approvals)
}

/// mu-051 P8b: a session that declared no approver (`approver: none`)
/// raises no prompt; the call is refused at once, in words that say it was
/// not a person's denial, and the turn goes on.
#[tokio::test]
async fn a_session_without_an_approver_refuses_without_a_prompt() {
    let (_loop, mut events_rx, approvals) =
        gated_loop(crate::agent::loop_::ApprovalPolicy::Refuse).await;
    let mut refusal = None;
    while let Some(ev) = events_rx.recv().await {
        match ev {
            AgentEvent::InputRequired { .. }
            | AgentEvent::InputResolved { .. }
            | AgentEvent::Attention { .. } => panic!("no prompt is raised: {ev:?}"),
            AgentEvent::ToolCallCompleted {
                is_error, content, ..
            } => refusal = Some((is_error, content)),
            AgentEvent::Done { .. } => break,
            _ => {}
        }
    }
    let (is_error, content) = refusal.expect("the call is answered");
    assert!(is_error, "{content}");
    assert!(content.contains("approver: none"), "{content}");
    assert!(content.contains("NOT a human denial"), "{content}");
    assert!(approvals.lock().unwrap().is_empty());
}

/// mu-051 P8b: an interactive session's prompt raises an attention event
/// and waits — well past the bound an undeclared session would deny at —
/// until a client answers it.
#[tokio::test(start_paused = true)]
async fn an_interactive_prompt_waits_and_asks_for_attention() {
    let (_loop, mut events_rx, approvals) =
        gated_loop(crate::agent::loop_::ApprovalPolicy::Interactive {
            deny_after_secs: None,
        })
        .await;
    let mut request_id = None;
    while let Some(ev) = events_rx.recv().await {
        match ev {
            AgentEvent::InputRequired {
                request_id: rid,
                expires_at_ms,
                ..
            } => {
                assert_eq!(expires_at_ms, None, "a waiting prompt has no deadline");
                request_id = Some(rid);
            }
            AgentEvent::Attention {
                reason,
                summary,
                request_id: about,
            } => {
                assert_eq!(reason, crate::protocol::AttentionReason::Approval);
                assert!(summary.contains("gated"), "{summary}");
                assert_eq!(about, request_id, "attention follows its prompt");
                break;
            }
            _ => {}
        }
    }
    let rid = request_id.expect("the prompt is raised");

    // Ten times the undeclared bound passes with nobody answering.
    tokio::time::sleep(std::time::Duration::from_secs(
        10 * crate::agent::loop_::DEFAULT_APPROVAL_TIMEOUT_SECS,
    ))
    .await;
    while let Ok(ev) = events_rx.try_recv() {
        assert!(
            !matches!(ev, AgentEvent::InputResolved { .. }),
            "an interactive prompt waits: {ev:?}"
        );
    }

    let sender = approvals
        .lock()
        .unwrap()
        .remove(&rid)
        .expect("the prompt is still open");
    sender.send(ApprovalDecision::Approve).expect("approve");
    let mut resolved = None;
    let mut ran = false;
    while let Some(ev) = events_rx.recv().await {
        match ev {
            AgentEvent::InputResolved { by, .. } => resolved = Some(by),
            AgentEvent::ToolCallCompleted {
                is_error, content, ..
            } => ran = !is_error && content.contains("tool ran"),
            AgentEvent::Done { .. } => break,
            _ => {}
        }
    }
    assert_eq!(resolved, Some(crate::protocol::ApprovalResolvedBy::Client));
    assert!(ran, "the approved call runs");
}

/// mu-051 P8b: an interactive session that set `deny_after_secs` denies an
/// unanswered prompt after it, recorded as our limit firing.
#[tokio::test(start_paused = true)]
async fn an_interactive_deny_after_denies_as_a_timeout() {
    let (_loop, mut events_rx, approvals) =
        gated_loop(crate::agent::loop_::ApprovalPolicy::Interactive {
            deny_after_secs: Some(30),
        })
        .await;
    let mut attention = false;
    let mut resolved = None;
    let mut refusal = String::new();
    while let Some(ev) = events_rx.recv().await {
        match ev {
            AgentEvent::InputRequired { expires_at_ms, .. } => {
                assert!(expires_at_ms.is_some(), "a bounded prompt has a deadline")
            }
            AgentEvent::Attention { .. } => attention = true,
            AgentEvent::InputResolved { decision, by, .. } => resolved = Some((decision, by)),
            AgentEvent::ToolCallCompleted { content, .. } => refusal = content,
            AgentEvent::Done { .. } => break,
            _ => {}
        }
    }
    assert!(attention, "the operator is still told");
    assert_eq!(
        resolved,
        Some((
            ApprovalDecision::Deny,
            crate::protocol::ApprovalResolvedBy::Timeout
        ))
    );
    assert!(refusal.contains("within 30s"), "{refusal}");
    assert!(refusal.contains("deny_after_secs"), "{refusal}");
    assert!(approvals.lock().unwrap().is_empty());
}

/// mu-051 P8a: a prompt the turn abandons is settled too, so no client is
/// left showing it: a cancel records `cancelled`, another input
/// `interrupted`, and the pending entry is gone either way.
#[tokio::test]
async fn an_abandoned_prompt_is_resolved() {
    use crate::protocol::ApprovalResolvedBy;
    for (input, expected) in [
        (AgentInput::Cancel, ApprovalResolvedBy::Cancelled),
        (
            AgentInput::UserMessage(user_msg("actually, stop"), None, None),
            ApprovalResolvedBy::Interrupted,
        ),
    ] {
        let provider = mock_provider_one_tool_call("gated", json!({"x": 1}));
        let tool = MockTool::ok("gated", "tool ran").with_policy(crate::agent::tool::ToolPolicy {
            permission: crate::agent::tool::PermissionLevel::Ask,
            ..Default::default()
        });
        let approvals: PendingApprovals = Arc::new(Mutex::new(std::collections::HashMap::new()));
        let cap: SessionCapability = Arc::new(Mutex::new(crate::capability::Capability::root()));
        let (events_tx, mut events_rx) = mpsc::channel(64);
        let loop_ = loop_with(
            Arc::new(provider),
            Arc::from("faux"),
            Arc::from("faux"),
            vec![Arc::new(tool) as Arc<dyn Tool>],
            AgentConfig::default(),
            events_tx,
            approvals.clone(),
            cap,
        );
        loop_
            .send(AgentInput::UserMessage(
                user_msg("please use gated"),
                None,
                None,
            ))
            .await
            .expect("send");
        let rid = loop {
            match events_rx.recv().await.expect("events") {
                AgentEvent::InputRequired { request_id, .. } => break request_id,
                _ => continue,
            }
        };
        loop_.send(input).await.expect("send");
        let resolved = loop {
            match events_rx.recv().await.expect("events") {
                AgentEvent::InputResolved {
                    request_id,
                    decision,
                    by,
                } => break (request_id, decision, by),
                AgentEvent::ToolCallCompleted { .. } => panic!("the prompt was not resolved first"),
                _ => continue,
            }
        };
        assert_eq!(resolved, (rid, ApprovalDecision::Deny, expected));
        assert!(approvals.lock().unwrap().is_empty());
    }
}

/// mu-bkjr: the dispatcher's argument-aware pre-flight (`Tool::validate`)
/// must short-circuit a call BEFORE firing `InputRequired`. This pins the
/// fix for mu-20l: previously, a tool with `PermissionLevel::Ask` whose
/// validate would reject would still dispatch an approval modal, wasting
/// a click on a doomed call.
#[tokio::test]
async fn mu_bkjr_validate_rejection_short_circuits_before_input_required() {
    let provider = mock_provider_one_tool_call("gated", json!({"x": 1}));
    let tool = MockTool::ok("gated", "tool would have run but...")
        .with_policy(crate::agent::tool::ToolPolicy {
            permission: crate::agent::tool::PermissionLevel::Ask,
            ..Default::default()
        })
        .with_validate_rejection("mock validate refused: bad argument shape");
    let approvals: PendingApprovals = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let cap: SessionCapability = Arc::new(Mutex::new(crate::capability::Capability::root()));
    let (events_tx, events_rx) = mpsc::channel(64);
    let loop_ = loop_with(
        Arc::new(provider),
        Arc::from("faux"),
        Arc::from("faux"),
        vec![Arc::new(tool) as Arc<dyn Tool>],
        AgentConfig::default(),
        events_tx,
        approvals.clone(),
        cap,
    );
    loop_
        .send(AgentInput::UserMessage(
            user_msg("trigger gated"),
            None,
            None,
        ))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let _outcome = loop_.join().await;
    let events = events_handle.await.expect("events drain");

    let mut got_input_required = false;
    let mut got_tool_completed_with_rejection = false;
    let mut got_done = false;
    for ev in &events {
        match ev {
            AgentEvent::InputRequired { .. } => got_input_required = true,
            AgentEvent::ToolCallCompleted {
                is_error, content, ..
            } => {
                if *is_error && content.contains("mock validate refused") {
                    got_tool_completed_with_rejection = true;
                }
            }
            AgentEvent::Done { .. } => got_done = true,
            _ => {}
        }
    }

    assert!(
        !got_input_required,
        "InputRequired must NOT fire when validate rejected (mu-bkjr)"
    );
    assert!(
        got_tool_completed_with_rejection,
        "ToolCallCompleted must carry the validate rejection reason"
    );
    assert!(got_done, "Done must fire after rejection");
    assert!(
        approvals.lock().unwrap().is_empty(),
        "no pending approval entries should remain — none were inserted"
    );
}

#[tokio::test]
async fn capability_refuses_tool_outside_allowed_set() {
    use crate::capability::Capability;
    use std::collections::HashSet;

    // Provider scripted to call "blocked" tool (not in the
    // session's capability set).
    let provider = mock_provider_one_tool_call("blocked", json!({"x": 1}));
    // A real tool by that name, so absence is not the reason for
    // failure — capability check is.
    let tool = MockTool::ok("blocked", "this should not run");
    // Session is attenuated to allow only "echo".
    let mut allowed = HashSet::new();
    allowed.insert("echo".to_string());
    let cap: SessionCapability = Arc::new(Mutex::new(Capability {
        allowed_tools: Some(allowed),
        ..Default::default()
    }));
    let approvals: PendingApprovals = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let (events_tx, mut events_rx) = mpsc::channel(64);
    let loop_ = loop_with(
        Arc::new(provider),
        Arc::from("faux"),
        Arc::from("faux"),
        vec![Arc::new(tool) as Arc<dyn Tool>],
        AgentConfig::default(),
        events_tx,
        approvals,
        cap,
    );
    loop_
        .send(AgentInput::UserMessage(user_msg("try blocked"), None, None))
        .await
        .unwrap();

    // Drain events. Expect: a Callout (warning) for the refusal,
    // then ToolCallCompleted with is_error=true, then Done.
    let mut got_capability_callout = false;
    let mut completed_content: Option<String> = None;
    let mut completed_is_error = false;
    while let Some(ev) = events_rx.recv().await {
        match ev {
            AgentEvent::Callout {
                category, title, ..
            } if category == "warning" && title.contains("capability refused") => {
                got_capability_callout = true;
            }
            AgentEvent::ToolCallCompleted {
                content, is_error, ..
            } => {
                completed_content = Some(content);
                completed_is_error = is_error;
            }
            AgentEvent::Done { .. } => break,
            _ => {}
        }
    }
    assert!(
        got_capability_callout,
        "expected a 'capability refused' callout"
    );
    let content = completed_content.expect("ToolCallCompleted should fire");
    assert!(completed_is_error, "capability refusal => is_error");
    assert!(
        content.contains("session capability"),
        "refusal message should name capability; got: {content}"
    );
    assert!(
        !content.contains("this should not run"),
        "tool body must not have executed; got: {content}"
    );
}

/// mu-c9b2l: an openai-chat `write` whose arguments were cut off mid-stream
/// reaches the loop marked, not as `{}`. The dispatcher answers with the size
/// and the append route, executes nothing, and the ask continues — the whole
/// point being that the model gets a fact it can act on instead of a generic
/// validation error it can only retry.
#[tokio::test]
async fn cut_off_tool_call_is_refused_with_a_legible_error() {
    use crate::agent::tool_call_cut::{CutCause, ToolCallCut};
    use crate::capability::Capability;

    let cut = ToolCallCut::new(85_622, CutCause::OutputLimit, Some(32 * 1024), None);
    let provider = mock_provider_one_tool_call("write", cut.marker_arguments());
    let tool = MockTool::ok("write", "this should not run");
    let cap: SessionCapability = Arc::new(Mutex::new(Capability::root()));
    let approvals: PendingApprovals = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let (events_tx, mut events_rx) = mpsc::channel(64);
    let loop_ = loop_with(
        Arc::new(provider),
        Arc::from("faux"),
        Arc::from("faux"),
        vec![Arc::new(tool) as Arc<dyn Tool>],
        AgentConfig::default(),
        events_tx,
        approvals,
        cap,
    );
    loop_
        .send(AgentInput::UserMessage(
            user_msg("write the game"),
            None,
            None,
        ))
        .await
        .unwrap();

    let mut cut_callout_body: Option<Value> = None;
    let mut completed: Option<(String, bool)> = None;
    let mut got_input_required = false;
    let mut assistant_texts: Vec<String> = Vec::new();
    while let Some(ev) = events_rx.recv().await {
        match ev {
            AgentEvent::Callout {
                category,
                title,
                body,
                context_refs,
                ..
            } if title == "tool call cut off" => {
                assert_eq!(category, "warning");
                assert!(
                    context_refs.contains(&"bead:mu-c9b2l".to_string()),
                    "callout should cite the bead; got {context_refs:?}"
                );
                cut_callout_body = Some(body);
            }
            AgentEvent::InputRequired { .. } => got_input_required = true,
            AgentEvent::ToolCallCompleted {
                content, is_error, ..
            } => completed = Some((content, is_error)),
            AgentEvent::AssistantTextFinalized { text } => assistant_texts.push(text),
            AgentEvent::Done { .. } => break,
            _ => {}
        }
    }

    let body = cut_callout_body.expect("a 'tool call cut off' callout");
    assert_eq!(body["tool"], "write");
    assert_eq!(body["argument_bytes"], 85_622);
    assert_eq!(body["cause"], "output_limit");
    assert_eq!(body["cap"], 32 * 1024);
    assert!(!got_input_required, "a cut call must not reach an approver");

    let (content, is_error) = completed.expect("ToolCallCompleted should fire");
    assert!(is_error, "a cut call is an error result");
    assert_eq!(
        content,
        "runtime: your `write` call hit the model's output limit after 84 KB; \
         nothing was executed. Split the work into smaller calls — write the first \
         part, then `write` the rest with `append: true`, keeping each part under ~16 KB."
    );
    assert!(
        !content.contains("this should not run"),
        "the tool body must not have executed; got: {content}"
    );

    // The scripted provider's second turn ran, so the ask carried on.
    assert!(
        assistant_texts.iter().any(|t| t == "ok"),
        "the next round should proceed normally; saw {assistant_texts:?}"
    );
}

#[tokio::test]
async fn capability_refuses_tool_missing_required_grant() {
    use crate::agent::tool::{PermissionLevel, RetryPolicy, SideEffects, ToolPolicy};
    use crate::capability::Capability;

    let provider = mock_provider_one_tool_call("infra_recon", json!({}));
    let tool = MockTool::ok("infra_recon", "this should not run").with_policy(ToolPolicy {
        side_effects: SideEffects::External,
        permission: PermissionLevel::Allow,
        retry: RetryPolicy::ModelDecides,
        required_grant: Some("infra.scout.readonly".to_string()),
        idempotent: false,
        ends_turn_on_success: false,
    });
    let cap: SessionCapability = Arc::new(Mutex::new(Capability::root()));
    let approvals: PendingApprovals = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let (events_tx, mut events_rx) = mpsc::channel(64);
    let loop_ = loop_with(
        Arc::new(provider),
        Arc::from("faux"),
        Arc::from("faux"),
        vec![Arc::new(tool) as Arc<dyn Tool>],
        AgentConfig::default(),
        events_tx,
        approvals,
        cap,
    );
    loop_
        .send(AgentInput::UserMessage(
            user_msg("run infra recon"),
            None,
            None,
        ))
        .await
        .unwrap();

    let mut got_capability_callout = false;
    let mut completed_content: Option<String> = None;
    let mut completed_is_error = false;
    while let Some(ev) = events_rx.recv().await {
        match ev {
            AgentEvent::Callout {
                category, title, ..
            } if category == "warning" && title.contains("capability refused") => {
                got_capability_callout = true;
            }
            AgentEvent::ToolCallCompleted {
                content, is_error, ..
            } => {
                completed_content = Some(content);
                completed_is_error = is_error;
            }
            AgentEvent::Done { .. } => break,
            _ => {}
        }
    }

    assert!(
        got_capability_callout,
        "expected capability refusal callout"
    );
    let content = completed_content.expect("ToolCallCompleted should fire");
    assert!(completed_is_error, "missing grant => is_error");
    assert!(
        content.contains("missing required grant `infra.scout.readonly`"),
        "refusal should name the missing grant; got: {content}"
    );
    assert!(!content.contains("this should not run"));
}

#[tokio::test]
async fn capability_allows_tool_when_required_grant_is_held() {
    use crate::agent::tool::{PermissionLevel, RetryPolicy, SideEffects, ToolPolicy};
    use crate::capability::{Capability, Grant};
    use std::collections::HashSet;

    let provider = mock_provider_one_tool_call("infra_recon", json!({}));
    let tool = MockTool::ok("infra_recon", "infra recon ran").with_policy(ToolPolicy {
        side_effects: SideEffects::External,
        permission: PermissionLevel::Allow,
        retry: RetryPolicy::ModelDecides,
        required_grant: Some("infra.scout.readonly".to_string()),
        idempotent: false,
        ends_turn_on_success: false,
    });
    let cap: SessionCapability = Arc::new(Mutex::new(Capability {
        grants: HashSet::from([Grant {
            name: "infra.scout.readonly".to_string(),
            policy: None,
        }]),
        ..Default::default()
    }));
    let approvals: PendingApprovals = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let (events_tx, mut events_rx) = mpsc::channel(64);
    let loop_ = loop_with(
        Arc::new(provider),
        Arc::from("faux"),
        Arc::from("faux"),
        vec![Arc::new(tool) as Arc<dyn Tool>],
        AgentConfig::default(),
        events_tx,
        approvals,
        cap,
    );
    loop_
        .send(AgentInput::UserMessage(
            user_msg("run infra recon"),
            None,
            None,
        ))
        .await
        .unwrap();

    let mut completed_content: Option<String> = None;
    let mut completed_is_error = true;
    while let Some(ev) = events_rx.recv().await {
        match ev {
            AgentEvent::ToolCallCompleted {
                content, is_error, ..
            } => {
                completed_content = Some(content);
                completed_is_error = is_error;
            }
            AgentEvent::Done { .. } => break,
            _ => {}
        }
    }

    assert!(!completed_is_error, "held grant should allow dispatch");
    assert_eq!(completed_content.as_deref(), Some("infra recon ran"));
}

#[tokio::test]
async fn capability_refuses_dispatch_when_the_capability_lock_is_poisoned() {
    use crate::agent::tool::{PermissionLevel, RetryPolicy, SideEffects, ToolPolicy};
    use crate::capability::{Capability, Grant};
    use std::collections::HashSet;

    let provider = mock_provider_one_tool_call("infra_recon", json!({}));
    let tool = MockTool::ok("infra_recon", "this should not run").with_policy(ToolPolicy {
        side_effects: SideEffects::External,
        permission: PermissionLevel::Allow,
        retry: RetryPolicy::ModelDecides,
        required_grant: Some("infra.scout.readonly".to_string()),
        idempotent: false,
        ends_turn_on_success: false,
    });
    let cap: SessionCapability = Arc::new(Mutex::new(Capability {
        grants: HashSet::from([Grant {
            name: "infra.scout.readonly".to_string(),
            policy: None,
        }]),
        ..Default::default()
    }));
    // Poison the session's capability lock: a panic while it is held.
    {
        let cap = cap.clone();
        let _ = std::thread::spawn(move || {
            let _guard = cap.lock().unwrap();
            panic!("poison the capability lock");
        })
        .join();
    }
    assert!(cap.is_poisoned());
    let approvals: PendingApprovals = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let (events_tx, mut events_rx) = mpsc::channel(64);
    let loop_ = loop_with(
        Arc::new(provider),
        Arc::from("faux"),
        Arc::from("faux"),
        vec![Arc::new(tool) as Arc<dyn Tool>],
        AgentConfig::default(),
        events_tx,
        approvals,
        cap,
    );
    loop_
        .send(AgentInput::UserMessage(
            user_msg("run infra recon"),
            None,
            None,
        ))
        .await
        .unwrap();

    let mut completed_content: Option<String> = None;
    let mut completed_is_error = true;
    while let Some(ev) = events_rx.recv().await {
        match ev {
            AgentEvent::ToolCallCompleted {
                content, is_error, ..
            } => {
                completed_content = Some(content);
                completed_is_error = is_error;
            }
            AgentEvent::Done { .. } => break,
            _ => {}
        }
    }

    // mu-aws-mi2-18xx1.4: a poisoned capability lock is a refusal, never a
    // skipped gate — the grant is held, but the gate cannot be evaluated.
    assert!(completed_is_error, "poisoned capability => refused");
    let content = completed_content.expect("ToolCallCompleted should fire");
    assert!(
        content.contains("lock was poisoned"),
        "refusal should name the poisoned lock; got: {content}"
    );
    assert!(!content.contains("this should not run"));
}

#[tokio::test]
async fn capability_refuses_tool_when_held_grant_carries_a_policy() {
    use crate::agent::tool::{PermissionLevel, RetryPolicy, SideEffects, ToolPolicy};
    use crate::capability::{Capability, Grant};
    use std::collections::HashSet;

    let provider = mock_provider_one_tool_call("infra_recon", json!({}));
    let tool = MockTool::ok("infra_recon", "this should not run").with_policy(ToolPolicy {
        side_effects: SideEffects::External,
        permission: PermissionLevel::Allow,
        retry: RetryPolicy::ModelDecides,
        required_grant: Some("infra.scout.readonly".to_string()),
        idempotent: false,
        ends_turn_on_success: false,
    });
    let cap: SessionCapability = Arc::new(Mutex::new(Capability {
        grants: HashSet::from([Grant {
            name: "infra.scout.readonly".to_string(),
            policy: Some(json!({"Statement": [{"Effect": "Deny"}]})),
        }]),
        ..Default::default()
    }));
    let approvals: PendingApprovals = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let (events_tx, mut events_rx) = mpsc::channel(64);
    let loop_ = loop_with(
        Arc::new(provider),
        Arc::from("faux"),
        Arc::from("faux"),
        vec![Arc::new(tool) as Arc<dyn Tool>],
        AgentConfig::default(),
        events_tx,
        approvals,
        cap,
    );
    loop_
        .send(AgentInput::UserMessage(
            user_msg("run infra recon"),
            None,
            None,
        ))
        .await
        .unwrap();

    let mut completed_content: Option<String> = None;
    let mut completed_is_error = true;
    while let Some(ev) = events_rx.recv().await {
        match ev {
            AgentEvent::ToolCallCompleted {
                content, is_error, ..
            } => {
                completed_content = Some(content);
                completed_is_error = is_error;
            }
            AgentEvent::Done { .. } => break,
            _ => {}
        }
    }

    // mu-aws-mi2-18xx1.4: a grant held with a narrowing policy is NOT
    // dispatchable, because no tool conveys the policy to its runner yet —
    // running would be fail-open on the policy axis.
    assert!(completed_is_error, "policied grant => refused");
    let content = completed_content.expect("ToolCallCompleted should fire");
    assert!(
        content.contains("held with a narrowing policy"),
        "refusal should name the policy; got: {content}"
    );
    assert!(!content.contains("this should not run"));
}

// ── mu-n25a: side-effects ceiling enforcement at dispatch ─────────

/// Run one scripted tool call under a given capability and return
/// `(saw_capability_callout, completed_content, completed_is_error)`.
/// The tool declares `declared` side-effects but `permission: Allow`
/// (the free-ride shape the gate must close) — so if it runs, the gate
/// failed.
async fn run_one_tool_with_side_effects(
    cap: crate::capability::Capability,
    declared: crate::agent::tool::SideEffects,
    tool_body: &str,
) -> (bool, Option<String>, bool) {
    use crate::agent::tool::{PermissionLevel, RetryPolicy, ToolPolicy};

    let provider = mock_provider_one_tool_call("effecter", json!({"x": 1}));
    let tool = MockTool::ok("effecter", tool_body).with_policy(ToolPolicy {
        side_effects: declared,
        permission: PermissionLevel::Allow, // would free-ride without the gate
        retry: RetryPolicy::ModelDecides,
        required_grant: None,
        idempotent: false,
        ends_turn_on_success: false,
    });
    let cap: SessionCapability = Arc::new(Mutex::new(cap));
    let approvals: PendingApprovals = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let (events_tx, mut events_rx) = mpsc::channel(64);
    let loop_ = loop_with(
        Arc::new(provider),
        Arc::from("faux"),
        Arc::from("faux"),
        vec![Arc::new(tool) as Arc<dyn Tool>],
        AgentConfig::default(),
        events_tx,
        approvals,
        cap,
    );
    loop_
        .send(AgentInput::UserMessage(
            user_msg("call effecter"),
            None,
            None,
        ))
        .await
        .unwrap();

    let mut saw_callout = false;
    let mut completed_content: Option<String> = None;
    let mut completed_is_error = false;
    while let Some(ev) = events_rx.recv().await {
        match ev {
            AgentEvent::Callout {
                category, title, ..
            } if category == "warning" && title.contains("capability refused") => {
                saw_callout = true;
            }
            AgentEvent::ToolCallCompleted {
                content, is_error, ..
            } => {
                completed_content = Some(content);
                completed_is_error = is_error;
            }
            AgentEvent::Done { .. } => break,
            _ => {}
        }
    }
    (saw_callout, completed_content, completed_is_error)
}

#[tokio::test]
async fn read_only_ceiling_refuses_execute_tool() {
    use crate::agent::tool::SideEffects;
    use crate::capability::Capability;

    let cap = Capability {
        max_side_effects: Some(SideEffects::ReadOnly),
        ..Default::default()
    };
    let (callout, content, is_error) =
        run_one_tool_with_side_effects(cap, SideEffects::Execute, "DANGER: this should not run")
            .await;

    assert!(callout, "expected a capability-refused callout");
    let content = content.expect("ToolCallCompleted should fire");
    assert!(is_error, "side-effects refusal => is_error");
    // mu-8stm.2 (1b): the refusal now carries the structured `disallowed_by`
    // reason (the SAME string discovery shows) instead of the old linear
    // "max_side_effects" wording — an Execute tool writes, which a read-only
    // posture forbids.
    assert!(
        content.contains("read-only") || content.contains("no filesystem writes"),
        "refusal should name the read-only posture; got: {content}"
    );
    assert!(
        !content.contains("DANGER"),
        "the Execute tool body must NOT have executed; got: {content}"
    );
}

#[tokio::test]
async fn read_only_ceiling_refuses_mutating_tool() {
    use crate::agent::tool::SideEffects;
    use crate::capability::Capability;

    let cap = Capability {
        max_side_effects: Some(SideEffects::ReadOnly),
        ..Default::default()
    };
    let (callout, content, is_error) =
        run_one_tool_with_side_effects(cap, SideEffects::Mutating, "wrote a file").await;

    assert!(callout, "expected a capability-refused callout");
    let content = content.expect("ToolCallCompleted should fire");
    assert!(is_error, "Mutating > ReadOnly ceiling => refused");
    assert!(
        !content.contains("wrote a file"),
        "the Mutating tool body must NOT have executed; got: {content}"
    );
}

#[tokio::test]
async fn root_ceiling_allows_execute_and_mutating_tools() {
    use crate::agent::tool::SideEffects;
    use crate::capability::Capability;

    // root() has max_side_effects: None (unrestricted) — back-compat.
    let (callout, content, is_error) =
        run_one_tool_with_side_effects(Capability::root(), SideEffects::Execute, "exec ran").await;
    assert!(!callout, "root session must NOT be refused");
    assert!(!is_error, "root ceiling allows Execute");
    assert_eq!(content.as_deref(), Some("exec ran"));

    let (callout, content, is_error) =
        run_one_tool_with_side_effects(Capability::root(), SideEffects::Mutating, "mutated").await;
    assert!(!callout, "root session must NOT be refused");
    assert!(!is_error, "root ceiling allows Mutating");
    assert_eq!(content.as_deref(), Some("mutated"));
}

#[tokio::test]
async fn mutating_ceiling_allows_mutating_but_refuses_execute() {
    use crate::agent::tool::SideEffects;
    use crate::capability::Capability;

    let mutating_cap = || Capability {
        max_side_effects: Some(SideEffects::Mutating),
        ..Default::default()
    };

    // At the ceiling: allowed.
    let (_, content, is_error) =
        run_one_tool_with_side_effects(mutating_cap(), SideEffects::Mutating, "edit ok").await;
    assert!(!is_error, "Mutating == ceiling is allowed");
    assert_eq!(content.as_deref(), Some("edit ok"));

    // Above the ceiling: refused.
    let (callout, content, is_error) =
        run_one_tool_with_side_effects(mutating_cap(), SideEffects::Execute, "nope").await;
    assert!(callout && is_error, "Execute > Mutating ceiling => refused");
    assert!(!content.unwrap().contains("nope"));
}

#[tokio::test]
async fn ask_permission_deny_synthesizes_error_result_without_running_tool() {
    let provider = mock_provider_one_tool_call("gated", json!({"x": 1}));
    let tool = MockTool::ok("gated", "this should not appear").with_policy(
        crate::agent::tool::ToolPolicy {
            permission: crate::agent::tool::PermissionLevel::Ask,
            ..Default::default()
        },
    );
    let approvals: PendingApprovals = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let cap: SessionCapability = Arc::new(Mutex::new(crate::capability::Capability::root()));
    let (events_tx, mut events_rx) = mpsc::channel(64);
    let loop_ = loop_with(
        Arc::new(provider),
        Arc::from("faux"),
        Arc::from("faux"),
        vec![Arc::new(tool) as Arc<dyn Tool>],
        AgentConfig::default(),
        events_tx,
        approvals.clone(),
        cap,
    );
    loop_
        .send(AgentInput::UserMessage(
            user_msg("please use gated"),
            None,
            None,
        ))
        .await
        .unwrap();

    // Wait for InputRequired, then DENY.
    let mut request_id: Option<String> = None;
    while let Some(ev) = events_rx.recv().await {
        if let AgentEvent::InputRequired {
            request_id: rid, ..
        } = ev
        {
            request_id = Some(rid);
            break;
        }
    }
    let rid = request_id.expect("InputRequired");
    let sender = approvals.lock().unwrap().remove(&rid).unwrap();
    sender.send(ApprovalDecision::Deny).unwrap();

    // The tool should NOT have been invoked; ToolCallCompleted
    // should report is_error=true with a "denied by user" message.
    let mut completed_ev: Option<(bool, String)> = None;
    while let Some(ev) = events_rx.recv().await {
        if let AgentEvent::ToolCallCompleted {
            is_error, content, ..
        } = ev
        {
            completed_ev = Some((is_error, content));
            break;
        }
    }
    let (is_error, content) = completed_ev.expect("ToolCallCompleted after deny");
    assert!(is_error, "denial should produce is_error=true");
    assert!(
        content.contains("denied"),
        "denial result content should mention 'denied'; got: {content}"
    );
    // The mock's "this should not appear" string must NOT be in
    // the completed event content — proving the tool didn't run.
    assert!(
        !content.contains("this should not appear"),
        "tool body must not have executed after deny; got: {content}"
    );
}

// ============================================================================
// mu-036 Phase B (mu-3ao): autonomous-mode tests
// ============================================================================
//
// These exercise the agent loop's RunMode::Autonomous path driven by
// AgentInput::StartAutonomous. They verify:
//   - iteration cap enforcement from the session's Capability (INV-2)
//   - SelfReport goal-status early termination
//   - INV-7: AutonomousTerminated is the LAST autonomy-namespace event
//   - defensive callout when capability is Disallowed at StartAutonomous
//     time (dispatch already gates this; the loop-side check is a
//     belt-and-braces re-verification)

fn spawn_loop_with_autonomy(
    provider: MockProvider,
    tools: Vec<MockTool>,
    config: AgentConfig,
    autonomy: crate::capability::AutonomyCapability,
) -> (AgentLoop, mpsc::Receiver<AgentEvent>) {
    let (events_tx, events_rx) = mpsc::channel(64);
    let provider: Arc<dyn Provider> = Arc::new(provider);
    let tools: Vec<Arc<dyn Tool>> = tools
        .into_iter()
        .map(|t| Arc::new(t) as Arc<dyn Tool>)
        .collect();
    let approvals: PendingApprovals = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let mut cap = crate::capability::Capability::root();
    cap.autonomy = autonomy;
    let capability: SessionCapability = Arc::new(Mutex::new(cap));
    let loop_ = loop_with(
        provider,
        Arc::from("faux"),
        Arc::from("faux"),
        tools,
        config,
        events_tx,
        approvals,
        capability,
    );
    (loop_, events_rx)
}

fn autonomy_allowed(max_iter: u32) -> crate::capability::AutonomyCapability {
    crate::capability::AutonomyCapability::Allowed {
        max_iterations: max_iter,
        max_wall_clock_ms: 60_000,
        max_total_tool_calls_in_autonomy: 100,
        allow_schedule_wakeup: false,
        allow_delegate_grader: false,
    }
}

fn last_autonomy_event(events: &[AgentEvent]) -> Option<&AgentEvent> {
    events.iter().rev().find(|e| {
        matches!(
            e,
            AgentEvent::AutonomousIterationStarted { .. }
                | AgentEvent::AutonomousIterationCompleted { .. }
                | AgentEvent::AutonomousTerminated { .. }
        )
    })
}

/// A-1: iteration cap enforcement.
///
/// Capability says max_iterations: 3. MockProvider responds with an
/// assistant message that lacks a `goal_status` marker → outcome is
/// always Continue. After 3 iterations, MaybeFinish trips the
/// IterationCap branch and emits AutonomousTerminated{IterationCap}.
#[tokio::test]
async fn a1_iteration_cap_terminates_at_capability_bound() {
    let provider = MockProvider::forever(vec![ProviderEvent::Done(assistant_text("working"))]);
    let (loop_, events_rx) = spawn_loop_with_autonomy(
        provider,
        vec![],
        AgentConfig::default(),
        autonomy_allowed(3),
    );

    loop_
        .send(AgentInput::StartAutonomous {
            goal: "drive 3 iterations".to_owned(),
            options: crate::protocol::AutonomyOptions::default(),
        })
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let _ = loop_.join().await;
    let events = events_handle.await.expect("events drain");

    let starts = events
        .iter()
        .filter(|e| matches!(e, AgentEvent::AutonomousIterationStarted { .. }))
        .count();
    let completes = events
        .iter()
        .filter(|e| matches!(e, AgentEvent::AutonomousIterationCompleted { .. }))
        .count();
    let terminates: Vec<&AgentEvent> = events
        .iter()
        .filter(|e| matches!(e, AgentEvent::AutonomousTerminated { .. }))
        .collect();
    assert_eq!(
        starts,
        3,
        "expected 3 iteration starts, kinds={:?}",
        events.iter().map(kind).collect::<Vec<_>>()
    );
    assert_eq!(completes, 3, "expected 3 iteration completes");
    assert_eq!(terminates.len(), 1, "expected exactly one terminate");
    match terminates[0] {
        AgentEvent::AutonomousTerminated { reason } => {
            assert!(
                matches!(reason, AutonomousTerminationReason::IterationCap),
                "expected IterationCap, got {reason:?}"
            );
        }
        other => panic!("unexpected: {other:?}"),
    }

    // INV-7: AutonomousTerminated is the LAST autonomy-namespace event.
    let last = last_autonomy_event(&events).expect("at least one autonomy event");
    assert!(
        matches!(last, AgentEvent::AutonomousTerminated { .. }),
        "INV-7: last autonomy event must be AutonomousTerminated; got {:?}",
        kind(last)
    );
}

#[tokio::test]
async fn autonomous_terminal_provider_error_completes_iteration_and_later_ask_runs() {
    let provider = MockProvider::new(vec![
        vec![ProviderEvent::Error("terminal provider failure".to_owned())],
        vec![ProviderEvent::Done(assistant_text("later ask accepted"))],
    ]);
    let (loop_, mut events_rx) = spawn_loop_with_autonomy(
        provider,
        vec![],
        AgentConfig::default(),
        autonomy_allowed(10),
    );

    loop_
        .send(AgentInput::StartAutonomous {
            goal: "hit provider error".to_owned(),
            options: crate::protocol::AutonomyOptions::default(),
        })
        .await
        .expect("send autonomous start");

    let mut events = Vec::new();
    loop {
        let event = timeout(Duration::from_secs(1), events_rx.recv())
            .await
            .expect("timed out waiting for autonomous error termination")
            .expect("event channel closed before autonomous error termination");
        let terminated = matches!(event, AgentEvent::AutonomousTerminated { .. });
        events.push(event);
        if terminated {
            break;
        }
    }

    loop_
        .send(AgentInput::UserMessage(
            user_msg("are you idle now?"),
            None,
            None,
        ))
        .await
        .expect("later ask should be accepted by the live loop");

    let events_handle = tokio::spawn(collect_events(events_rx));
    let _ = loop_.join().await;
    events.extend(events_handle.await.expect("events drain"));

    let terminates: Vec<&AgentEvent> = events
        .iter()
        .filter(|e| matches!(e, AgentEvent::AutonomousTerminated { .. }))
        .collect();
    assert_eq!(terminates.len(), 1, "expected one autonomous termination");
    match terminates[0] {
        AgentEvent::AutonomousTerminated { reason } => assert!(
            matches!(reason, AutonomousTerminationReason::Errored { .. }),
            "expected provider error termination, got {reason:?}"
        ),
        other => panic!("unexpected: {other:?}"),
    }

    let completed_idx = events
        .iter()
        .position(|event| {
            matches!(
                event,
                AgentEvent::AutonomousIterationCompleted {
                    outcome: AutonomousIterationOutcome::IterationError { .. },
                    ..
                }
            )
        })
        .expect("provider error did not complete the in-flight iteration");
    let terminate_idx = events
        .iter()
        .position(|event| matches!(event, AgentEvent::AutonomousTerminated { .. }))
        .expect("terminate index");
    assert!(
        completed_idx < terminate_idx,
        "INV-6/7: iteration completion must precede autonomous termination"
    );

    let later_answered = events.iter().any(|e| match e {
        AgentEvent::MessageEnd {
            message: AgentMessage::Assistant(msg),
        } => msg.content.iter().any(|block| {
            matches!(
                block,
                ContentBlock::Text { text } if text.contains("later ask accepted")
            )
        }),
        _ => false,
    });
    assert!(
        later_answered,
        "later idle ask did not receive provider response"
    );

    let later_autonomy = events[terminate_idx + 1..]
        .iter()
        .any(|e| matches!(e, AgentEvent::AutonomousIterationStarted { .. }));
    assert!(
        !later_autonomy,
        "stale autonomous mode restarted after error"
    );
}

/// A-2: SelfReport goal_status:satisfied early termination.
///
/// Iteration 1: provider yields a plain message (no marker → Continue).
/// Iteration 2: provider yields a message containing the terse marker
/// `goal_status:satisfied`. extract_goal_status finds it, MaybeFinish
/// emits AutonomousTerminated{GoalMet}.
#[tokio::test]
async fn a2_self_report_goal_met_early_termination() {
    let provider = MockProvider::new(vec![
        vec![ProviderEvent::Done(assistant_text("iteration 1 work"))],
        vec![ProviderEvent::Done(assistant_text(
            "iteration 2 done. goal_status:satisfied",
        ))],
    ]);
    let (loop_, events_rx) = spawn_loop_with_autonomy(
        provider,
        vec![],
        AgentConfig::default(),
        autonomy_allowed(10),
    );

    loop_
        .send(AgentInput::StartAutonomous {
            goal: "stop at iteration 2".to_owned(),
            options: crate::protocol::AutonomyOptions::default(),
        })
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let _ = loop_.join().await;
    let events = events_handle.await.expect("events drain");

    let starts = events
        .iter()
        .filter(|e| matches!(e, AgentEvent::AutonomousIterationStarted { .. }))
        .count();
    assert_eq!(
        starts, 2,
        "expected exactly 2 iteration starts (early term)"
    );

    let terminates: Vec<&AgentEvent> = events
        .iter()
        .filter(|e| matches!(e, AgentEvent::AutonomousTerminated { .. }))
        .collect();
    assert_eq!(terminates.len(), 1, "expected one terminate");
    match terminates[0] {
        AgentEvent::AutonomousTerminated { reason } => {
            assert!(
                matches!(reason, AutonomousTerminationReason::GoalMet { .. }),
                "expected GoalMet, got {reason:?}"
            );
        }
        other => panic!("unexpected: {other:?}"),
    }

    // INV-7: AutonomousTerminated is the LAST autonomy-namespace event.
    let last = last_autonomy_event(&events).expect("at least one autonomy event");
    assert!(
        matches!(last, AgentEvent::AutonomousTerminated { .. }),
        "INV-7: last autonomy event must be AutonomousTerminated; got {:?}",
        kind(last)
    );
}

#[tokio::test]
async fn autonomous_buffered_user_after_nonterminal_turn_drives_next_iteration_without_synthetic() {
    let (provider, gate) = MockProvider::gated_first(
        vec![ProviderEvent::Done(assistant_text(
            "not done goal_status:continue",
        ))],
        vec![vec![ProviderEvent::Done(assistant_text(
            "now finished goal_status:satisfied",
        ))]],
    );
    let (loop_, events_rx) = spawn_loop_with_autonomy(
        provider,
        vec![],
        AgentConfig::default(),
        autonomy_allowed(10),
    );

    loop_
        .send(AgentInput::StartAutonomous {
            goal: "continue after buffered input".to_owned(),
            options: crate::protocol::AutonomyOptions::default(),
        })
        .await
        .expect("send autonomous start");
    tokio::time::sleep(Duration::from_millis(20)).await;
    loop_
        .send(AgentInput::UserMessage(
            user_msg("external motivation for iteration two"),
            None,
            None,
        ))
        .await
        .expect("send buffered follow-up");
    tokio::time::sleep(Duration::from_millis(20)).await;
    let _ = gate.send(());

    let events_handle = tokio::spawn(collect_events(events_rx));
    let _ = loop_.join().await;
    let events = events_handle.await.expect("events drain");

    let completed_idx = events
        .iter()
        .position(|event| {
            matches!(
                event,
                AgentEvent::AutonomousIterationCompleted { iteration: 1, .. }
            )
        })
        .expect("iteration 1 completion");
    let followup_user_start = events[completed_idx + 1..]
        .iter()
        .position(|event| match event {
            AgentEvent::MessageStart {
                message: AgentMessage::User { content },
            } => content.contains("external motivation for iteration two"),
            _ => false,
        })
        .map(|i| i + completed_idx + 1)
        .expect("buffered external user start");
    let iter2_started_idx = events[completed_idx + 1..]
        .iter()
        .position(|event| {
            matches!(
                event,
                AgentEvent::AutonomousIterationStarted { iteration: 2, .. }
            )
        })
        .map(|i| i + completed_idx + 1)
        .expect("iteration 2 start");
    let second_turn_start = events[iter2_started_idx + 1..]
        .iter()
        .position(|event| matches!(event, AgentEvent::TurnStart))
        .map(|i| i + iter2_started_idx + 1)
        .expect("second provider turn");

    assert!(
        completed_idx < followup_user_start
            && followup_user_start < iter2_started_idx
            && iter2_started_idx < second_turn_start,
        "external input must precede the next autonomous iteration start/model call; kinds={:?}",
        events.iter().map(kind).collect::<Vec<_>>()
    );
    assert!(
        !events.iter().any(|event| matches!(
            event,
            AgentEvent::MessageStart {
                message: AgentMessage::User { content },
            } if content.contains("iteration 2: continue toward the goal")
        )),
        "queued external input must suppress the synthetic continuation message"
    );
}

#[tokio::test]
async fn buffered_schedule_wakeup_owns_next_autonomous_iteration() {
    let (provider, gate) = MockProvider::gated_first(
        vec![ProviderEvent::Done(assistant_text(
            "not done goal_status:continue",
        ))],
        vec![vec![ProviderEvent::Done(assistant_text(
            "now finished goal_status:satisfied",
        ))]],
    );
    let (loop_, mut events_rx) = spawn_loop_with_autonomy(
        provider,
        vec![],
        AgentConfig::default(),
        autonomy_allowed_wakeup(3, 60_000),
    );

    loop_
        .send(AgentInput::StartAutonomous {
            goal: "sleep after this turn".to_owned(),
            options: crate::protocol::AutonomyOptions::default(),
        })
        .await
        .expect("send autonomous start");
    tokio::time::sleep(Duration::from_millis(20)).await;
    let wake_reason = "resume after the buffered wake".to_owned();
    loop_
        .send(AgentInput::ScheduleWakeup {
            wake_at_unix_ms: now_unix_ms() + 50,
            reason: wake_reason.clone(),
        })
        .await
        .expect("send buffered wakeup");
    tokio::time::sleep(Duration::from_millis(20)).await;
    let _ = gate.send(());

    let events = timeout(
        Duration::from_secs(5),
        collect_until_terminated(&mut events_rx),
    )
    .await
    .expect("autonomous run terminated within timeout");
    drop(loop_);

    let starts: Vec<(u32, &str)> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::AutonomousIterationStarted {
                iteration,
                motivation,
            } => Some((*iteration, motivation.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(
        starts,
        vec![
            (1, "Autonomous goal: sleep after this turn"),
            (2, wake_reason.as_str())
        ],
        "the wakeup must be the sole owner of iteration 2; kinds={:?}",
        events.iter().map(kind).collect::<Vec<_>>()
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(
                event,
                AgentEvent::AutonomousIterationCompleted { iteration: 1, .. }
            ))
            .count(),
        1,
        "iteration 1 must be completed exactly once by the wakeup path"
    );
    assert!(
        !events.iter().any(|event| matches!(
            event,
            AgentEvent::MessageStart {
                message: AgentMessage::User { content },
            } if content.contains("iteration 2: continue toward the goal")
        )),
        "no stale synthetic continuation may survive across sleep"
    );
}

#[tokio::test]
async fn satisfied_autonomous_turn_ignores_buffered_schedule_wakeup() {
    let (provider, gate) = MockProvider::gated_first(
        vec![ProviderEvent::Done(assistant_text(
            "finished goal_status:satisfied",
        ))],
        vec![],
    );
    let (loop_, events_rx) = spawn_loop_with_autonomy(
        provider,
        vec![],
        AgentConfig::default(),
        autonomy_allowed_wakeup(3, 60_000),
    );

    loop_
        .send(AgentInput::StartAutonomous {
            goal: "finish instead of sleeping".to_owned(),
            options: crate::protocol::AutonomyOptions::default(),
        })
        .await
        .expect("send autonomous start");
    tokio::time::sleep(Duration::from_millis(20)).await;
    loop_
        .send(AgentInput::ScheduleWakeup {
            wake_at_unix_ms: now_unix_ms() + 60_000,
            reason: "this wake must be ignored".to_owned(),
        })
        .await
        .expect("send buffered wakeup");
    tokio::time::sleep(Duration::from_millis(20)).await;
    let _ = gate.send(());

    let events_handle = tokio::spawn(collect_events(events_rx));
    let _ = loop_.join().await;
    let events = events_handle.await.expect("events drain");

    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::AutonomousIterationCompleted {
            iteration: 1,
            outcome: AutonomousIterationOutcome::GoalMet { .. },
        }
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::AutonomousTerminated {
            reason: AutonomousTerminationReason::GoalMet { .. },
        }
    )));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::AutonomousScheduledWakeup { .. })),
        "a satisfied run must terminate without parking"
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, AgentEvent::AutonomousIterationStarted { .. }))
            .count(),
        1,
        "the ignored wakeup must not start another iteration"
    );
}

#[tokio::test]
async fn exhausted_autonomous_bound_ignores_buffered_schedule_wakeup() {
    let (provider, gate) = MockProvider::gated_first(
        vec![ProviderEvent::Done(assistant_text(
            "not finished goal_status:continue",
        ))],
        vec![],
    );
    let (loop_, events_rx) = spawn_loop_with_autonomy(
        provider,
        vec![],
        AgentConfig::default(),
        autonomy_allowed_wakeup(1, 60_000),
    );

    loop_
        .send(AgentInput::StartAutonomous {
            goal: "stop at the iteration cap instead of sleeping".to_owned(),
            options: crate::protocol::AutonomyOptions::default(),
        })
        .await
        .expect("send autonomous start");
    tokio::time::sleep(Duration::from_millis(20)).await;
    loop_
        .send(AgentInput::ScheduleWakeup {
            wake_at_unix_ms: now_unix_ms() + 60_000,
            reason: "this wake must not defer the exhausted bound".to_owned(),
        })
        .await
        .expect("send buffered wakeup");
    tokio::time::sleep(Duration::from_millis(20)).await;
    let _ = gate.send(());

    let events_handle = tokio::spawn(collect_events(events_rx));
    let _ = loop_.join().await;
    let events = events_handle.await.expect("events drain");

    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::AutonomousIterationCompleted {
            iteration: 1,
            outcome: AutonomousIterationOutcome::Continue,
        }
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::AutonomousTerminated {
            reason: AutonomousTerminationReason::IterationCap,
        }
    )));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::AutonomousScheduledWakeup { .. })),
        "an exhausted run must terminate without parking"
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, AgentEvent::AutonomousIterationStarted { .. }))
            .count(),
        1,
        "the ignored wakeup must not start another iteration"
    );
}

#[tokio::test]
async fn autonomous_buffered_user_after_end_turn_still_emits_lifecycle_before_followup() {
    let (provider, gate) = MockProvider::gated_first(
        vec![ProviderEvent::Done(assistant_text(
            "finished goal_status:satisfied",
        ))],
        vec![vec![ProviderEvent::Done(assistant_text(
            "follow-up answered",
        ))]],
    );
    let (loop_, events_rx) = spawn_loop_with_autonomy(
        provider,
        vec![],
        AgentConfig::default(),
        autonomy_allowed(10),
    );

    loop_
        .send(AgentInput::StartAutonomous {
            goal: "finish while follow-up is queued".to_owned(),
            options: crate::protocol::AutonomyOptions::default(),
        })
        .await
        .expect("send autonomous start");
    tokio::time::sleep(Duration::from_millis(20)).await;
    loop_
        .send(AgentInput::UserMessage(
            user_msg("follow-up after autonomous answer"),
            None,
            None,
        ))
        .await
        .expect("send buffered follow-up");
    tokio::time::sleep(Duration::from_millis(20)).await;
    let _ = gate.send(());

    let events_handle = tokio::spawn(collect_events(events_rx));
    let _ = loop_.join().await;
    let events = events_handle.await.expect("events drain");

    let autonomous_assistant_end = events
        .iter()
        .position(|event| match event {
            AgentEvent::MessageEnd {
                message: AgentMessage::Assistant(msg),
            } => msg.content.iter().any(|block| {
                matches!(block, ContentBlock::Text { text } if text.contains("finished goal_status:satisfied"))
            }),
            _ => false,
        })
        .expect("autonomous assistant MessageEnd");
    let completed_idx = events[autonomous_assistant_end + 1..]
        .iter()
        .position(|event| matches!(event, AgentEvent::AutonomousIterationCompleted { .. }))
        .map(|i| i + autonomous_assistant_end + 1)
        .expect("buffered follow-up must not suppress iteration completion");
    let terminated_idx = events[autonomous_assistant_end + 1..]
        .iter()
        .position(|event| matches!(event, AgentEvent::AutonomousTerminated { .. }))
        .map(|i| i + autonomous_assistant_end + 1)
        .expect("buffered follow-up must not suppress autonomous termination");
    let done_idx = events[autonomous_assistant_end + 1..]
        .iter()
        .position(|event| matches!(event, AgentEvent::Done { .. }))
        .map(|i| i + autonomous_assistant_end + 1)
        .expect("terminal autonomous run must emit Done before follow-up");
    let followup_user_start = events
        .iter()
        .enumerate()
        .filter(|(_, event)| {
            matches!(
                event,
                AgentEvent::MessageStart {
                    message: AgentMessage::User { .. }
                }
            )
        })
        .nth(1)
        .map(|(i, _)| i)
        .expect("follow-up user MessageStart");
    let followup_assistant_end = events[followup_user_start + 1..]
        .iter()
        .position(|event| {
            match event {
            AgentEvent::MessageEnd {
                message: AgentMessage::Assistant(msg),
            } => msg.content.iter().any(|block| {
                matches!(block, ContentBlock::Text { text } if text.contains("follow-up answered"))
            }),
            _ => false,
        }
        })
        .map(|i| i + followup_user_start + 1)
        .expect("queued follow-up must receive its own provider answer");
    let followup_done = events[followup_assistant_end + 1..]
        .iter()
        .position(|event| matches!(event, AgentEvent::Done { .. }))
        .map(|i| i + followup_assistant_end + 1)
        .expect("queued follow-up must receive its own Done");

    assert!(
        autonomous_assistant_end < completed_idx
            && completed_idx < terminated_idx
            && terminated_idx < done_idx
            && done_idx < followup_user_start
            && followup_user_start < followup_assistant_end
            && followup_assistant_end < followup_done,
        "lifecycle must close the autonomous turn before queued follow-up runs as a fresh ask; kinds={:?}",
        events.iter().map(kind).collect::<Vec<_>>()
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, AgentEvent::Done { .. }))
            .count(),
        2,
        "autonomous run and queued follow-up must have distinct Done termini"
    );
}

/// Historical trace regression for daemon `abbeda352f5b553c`, session 1:
/// event 783 finalized the autonomous assistant response, event 784 posted a
/// mailbox wake, and the log then ended without iteration completion or Done.
/// Reproduce that causal shape without committing the private raw JSONL.
#[tokio::test]
async fn autonomous_buffered_mailbox_after_end_turn_closes_before_mailbox_turn() {
    let (provider, gate) = MockProvider::gated_first(
        vec![ProviderEvent::Done(assistant_text(
            "finished goal_status:satisfied",
        ))],
        vec![vec![ProviderEvent::Done(assistant_text(
            "mailbox follow-up answered",
        ))]],
    );
    let (loop_, events_rx) = spawn_loop_with_autonomy(
        provider,
        vec![],
        AgentConfig::default(),
        autonomy_allowed(10),
    );

    loop_
        .send(AgentInput::StartAutonomous {
            goal: "finish while mailbox wake is queued".to_owned(),
            options: crate::protocol::AutonomyOptions::default(),
        })
        .await
        .expect("send autonomous start");
    tokio::time::sleep(Duration::from_millis(20)).await;
    loop_
        .send(AgentInput::MailboxMessage {
            from_session_id: "session-worker".to_owned(),
            message_kind: "worker_status".to_owned(),
            subject: "worker completed".to_owned(),
            seq: 784,
        })
        .await
        .expect("send buffered mailbox wake");
    tokio::time::sleep(Duration::from_millis(20)).await;
    let _ = gate.send(());

    let events_handle = tokio::spawn(collect_events(events_rx));
    let _ = loop_.join().await;
    let events = events_handle.await.expect("events drain");

    let completed = events
        .iter()
        .position(|event| matches!(event, AgentEvent::AutonomousIterationCompleted { .. }))
        .expect("mailbox wake must not suppress iteration completion");
    let terminated = events
        .iter()
        .position(|event| matches!(event, AgentEvent::AutonomousTerminated { .. }))
        .expect("mailbox wake must not suppress autonomous termination");
    let first_done = events
        .iter()
        .position(|event| matches!(event, AgentEvent::Done { .. }))
        .expect("autonomous run must emit Done");
    let mailbox_start = events
        .iter()
        .position(|event| {
            matches!(
                event,
                AgentEvent::MessageStart {
                    message: AgentMessage::User { content }
                } if content.contains("[Mailbox]") && content.contains("worker completed")
            )
        })
        .expect("mailbox wake must become a user message");
    let mailbox_answer = events
        .iter()
        .position(|event| match event {
            AgentEvent::MessageEnd {
                message: AgentMessage::Assistant(msg),
            } => msg.content.iter().any(|block| {
                matches!(block, ContentBlock::Text { text } if text.contains("mailbox follow-up answered"))
            }),
            _ => false,
        })
        .expect("mailbox turn must receive its provider answer");
    let done_count = events
        .iter()
        .filter(|event| matches!(event, AgentEvent::Done { .. }))
        .count();

    assert!(
        completed < terminated
            && terminated < first_done
            && first_done < mailbox_start
            && mailbox_start < mailbox_answer,
        "autonomous lifecycle must close before the queued mailbox turn; kinds={:?}",
        events.iter().map(kind).collect::<Vec<_>>()
    );
    assert_eq!(
        done_count, 2,
        "autonomous and mailbox turns need distinct Done events"
    );
}

/// A-3: defensive Disallowed callout.
///
/// Dispatch already gates start_autonomous on AutonomyCapability::Allowed;
/// the loop-side defensive check ensures that if a capability is
/// revoked (or the test bypasses dispatch), no autonomous events fire
/// and a warning callout surfaces. Verifies INV-1's belt-and-braces
/// enforcement.
#[tokio::test]
async fn a3_disallowed_defensive_callout_no_autonomy_events() {
    let provider = MockProvider::forever(vec![ProviderEvent::Done(assistant_text(
        "should not be reached",
    ))]);
    let (loop_, events_rx) = spawn_loop_with_autonomy(
        provider,
        vec![],
        AgentConfig::default(),
        crate::capability::AutonomyCapability::Disallowed,
    );

    loop_
        .send(AgentInput::StartAutonomous {
            goal: "should be refused".to_owned(),
            options: crate::protocol::AutonomyOptions::default(),
        })
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let _ = loop_.join().await;
    let events = events_handle.await.expect("events drain");

    // No autonomous-namespace events at all.
    let any_autonomy = events.iter().any(|e| {
        matches!(
            e,
            AgentEvent::AutonomousIterationStarted { .. }
                | AgentEvent::AutonomousIterationCompleted { .. }
                | AgentEvent::AutonomousTerminated { .. }
        )
    });
    assert!(
        !any_autonomy,
        "no autonomy events expected on Disallowed; saw {:?}",
        events.iter().map(kind).collect::<Vec<_>>()
    );

    // A warning Callout with the INV-1 reason was emitted.
    let warning_seen = events.iter().any(|e| match e {
        AgentEvent::Callout { category, body, .. } => {
            category == "warning"
                && body
                    .get("reason")
                    .and_then(|r| r.as_str())
                    .map(|s| s.contains("Disallowed") || s.contains("INV-1"))
                    .unwrap_or(false)
        }
        _ => false,
    });
    assert!(
        warning_seen,
        "expected a warning callout citing Disallowed / INV-1; events={:?}",
        events.iter().map(kind).collect::<Vec<_>>()
    );
}

// ============================================================================
// mu-kgu.4: threshold-triggered compaction-policy dispatch
// ============================================================================
//
// These tests exercise the per-turn threshold check + policy dispatch
// the loop runs between `assemble_rope` and `renderer.render`. The
// integration contract (per the mu-kgu.4 bead):
//   - Default `NoCompactionPolicy` → no `CompactionAssembly` event
//     ever fires, no matter how large the rope.
//   - A real policy that returns a non-identity rope → exactly one
//     `CompactionAssembly` fires per render where the renderer-
//     estimated token cost crosses the configured threshold.
//   - The compaction call MUST NOT block a turn: identity returns
//     and policy failures are silent on the wire path.

use crate::context::{
    CompactionDecision, CompactionPolicy, CompactionResult, RetainedRope as ContextRope,
};

/// Mock compaction policy that drops the second half of the rope's
/// spans. Records `Dropped` decisions for each removed span. Used to
/// drive the "exactly one CompactionAssembly fires" test path.
struct EvictHalfPolicy;

impl CompactionPolicy for EvictHalfPolicy {
    fn compact(&self, rope: &ContextRope, _target_tokens: usize) -> CompactionResult {
        let spans = rope.spans();
        let keep = spans.len() / 2;
        let kept: Vec<_> = spans.iter().take(keep).cloned().collect();
        let decisions: Vec<CompactionDecision> = spans
            .iter()
            .skip(keep)
            .map(|s| CompactionDecision::Dropped {
                span_id: s.id.to_string(),
                reason: "evict-half mock".to_owned(),
            })
            .collect();
        CompactionResult {
            rope: ContextRope::from_spans(kept),
            decisions,
            tokens_before: 0,
            tokens_after: 0,
            wall_clock_us: 0,
        }
    }

    fn policy_label(&self) -> &'static str {
        "evict-half-mock"
    }
}

/// Provider wrapper that adds a custom compaction policy on top of an
/// inner `MockProvider`. The wire path (`stream()`, `renderer()`,
/// `cache_strategy()`) delegates verbatim; only `compaction_policy()`
/// differs.
struct MockProviderWithCompaction {
    inner: MockProvider,
    policy: Arc<dyn CompactionPolicy>,
}

#[async_trait]
impl Provider for MockProviderWithCompaction {
    async fn stream(
        &self,
        system_prompt: Option<&str>,
        effort: Option<&str>,
        input: MessageInput<'_>,
        tools: &[ToolSpec],
        cancel_rx: oneshot::Receiver<()>,
    ) -> Result<BoxStream<'static, ProviderEvent>, ProviderError> {
        self.inner
            .stream(system_prompt, effort, input, tools, cancel_rx)
            .await
    }

    fn compaction_policy(&self) -> Arc<dyn CompactionPolicy> {
        Arc::clone(&self.policy)
    }
}

fn spawn_loop_with_provider(
    provider: Arc<dyn Provider>,
    config: AgentConfig,
) -> (AgentLoop, mpsc::Receiver<AgentEvent>) {
    let (events_tx, events_rx) = mpsc::channel(64);
    let approvals: PendingApprovals = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let capability: SessionCapability = Arc::new(Mutex::new(crate::capability::Capability::root()));
    let loop_ = loop_with(
        provider,
        Arc::from("faux"),
        Arc::from("faux"),
        vec![],
        config,
        events_tx,
        approvals,
        capability,
    );
    (loop_, events_rx)
}

/// mu-kgu.4 — default `NoCompactionPolicy` MUST NOT emit
/// `CompactionAssembly` even when the threshold is set low enough that
/// any non-trivial rope crosses it. The dispatch fires; the
/// no-op result has the same shape as the input. The contract holds
/// REGARDLESS of threshold — what matters is that the loop never
/// observed a compaction event, because the default policy's
/// `policy_label() == "no-compaction"` is the signal that "the loop
/// chose to skip emitting nothing useful." Today the loop emits
/// regardless of policy_label when threshold is crossed, BUT
/// `AgentConfig::default().compaction_threshold = None` means
/// `DEFAULT_COMPACTION_THRESHOLD = 150_000` — which any reasonable
/// test conversation falls well under. So the simplest expression of
/// "default behavior" is: with default config, no
/// CompactionAssembly events appear in normal-sized conversations.
#[tokio::test]
async fn kgu4_default_config_does_not_emit_compaction_assembly() {
    let provider = MockProvider::new(vec![vec![
        ProviderEvent::TextDelta("hi".into()),
        ProviderEvent::Done(assistant_text("hi")),
    ]]);
    let (loop_, events_rx) = spawn_loop(provider, vec![], AgentConfig::default());

    loop_
        .send(AgentInput::UserMessage(user_msg("hello there"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let outcome = loop_.join().await;
    let events = events_handle.await.expect("events drain");

    assert_eq!(outcome, Outcome::Done(StopReason::EndTurn));
    let compaction_events: Vec<&AgentEvent> = events
        .iter()
        .filter(|e| matches!(e, AgentEvent::CompactionAssembly { .. }))
        .collect();
    assert!(
        compaction_events.is_empty(),
        "default AgentConfig + default NoCompactionPolicy must produce no \
         CompactionAssembly events; saw {} ({:?})",
        compaction_events.len(),
        events.iter().map(kind).collect::<Vec<_>>(),
    );
}

/// mu-kgu.4 — with a real policy (`EvictHalfPolicy`) and a threshold
/// low enough that the initial rope crosses it, the loop MUST emit
/// exactly one `CompactionAssembly` event per render where the
/// threshold is crossed. The post-compaction rope shrinks; subsequent
/// renders may or may not re-trigger depending on size. For this
/// single-turn ask, the count is exactly one.
#[tokio::test]
async fn kgu4_evict_half_policy_fires_compaction_assembly_when_threshold_crossed() {
    let inner = MockProvider::new(vec![vec![
        ProviderEvent::TextDelta("hi".into()),
        ProviderEvent::Done(assistant_text("hi")),
    ]]);
    let provider: Arc<dyn Provider> = Arc::new(MockProviderWithCompaction {
        inner,
        policy: Arc::new(EvictHalfPolicy),
    });
    // Threshold set well below any non-trivial rope. The single user
    // message alone projects to multiple spans; the chars-per-4
    // estimator easily exceeds 1 token.
    let config = AgentConfig {
        compaction_threshold: Some(1),
        compaction_policy_override: None,
        ..AgentConfig::default()
    };
    let (loop_, events_rx) = spawn_loop_with_provider(provider, config);
    loop_
        .send(AgentInput::UserMessage(
            user_msg("this user message has enough text to estimate non-zero tokens"),
            None,
            None,
        ))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let outcome = loop_.join().await;
    let events = events_handle.await.expect("events drain");

    assert_eq!(outcome, Outcome::Done(StopReason::EndTurn));

    let compaction_events: Vec<&AgentEvent> = events
        .iter()
        .filter(|e| matches!(e, AgentEvent::CompactionAssembly { .. }))
        .collect();
    assert_eq!(
        compaction_events.len(),
        1,
        "exactly one CompactionAssembly expected on a single-turn ask \
         with threshold crossed; saw {} ({:?})",
        compaction_events.len(),
        events.iter().map(kind).collect::<Vec<_>>(),
    );
    let AgentEvent::CompactionAssembly {
        policy_id,
        tokens_before,
        tokens_after,
        decisions,
        ..
    } = compaction_events[0]
    else {
        unreachable!("filter guaranteed CompactionAssembly variant")
    };
    assert_eq!(policy_id, "evict-half-mock", "policy_label propagated");
    assert!(
        *tokens_before > 0,
        "tokens_before should reflect a non-empty rope"
    );
    assert!(
        tokens_after <= tokens_before,
        "evict-half must not grow the rope ({tokens_after} > {tokens_before})"
    );
    assert!(
        !decisions.is_empty(),
        "evict-half drops at least one span on a non-trivial rope; got {} decisions",
        decisions.len()
    );

    // CompactionAssembly precedes ContextAssembly on the wire (their
    // shared model_call_id pairs them in the operator view).
    let positions: Vec<usize> = events
        .iter()
        .enumerate()
        .filter_map(|(i, e)| match e {
            AgentEvent::CompactionAssembly { .. } | AgentEvent::ContextAssembly { .. } => Some(i),
            _ => None,
        })
        .collect();
    assert_eq!(
        positions.len(),
        2,
        "expected one CompactionAssembly and one ContextAssembly; got {positions:?}"
    );
    assert!(
        matches!(events[positions[0]], AgentEvent::CompactionAssembly { .. }),
        "CompactionAssembly must precede ContextAssembly"
    );
    assert!(
        matches!(events[positions[1]], AgentEvent::ContextAssembly { .. }),
        "ContextAssembly must follow CompactionAssembly"
    );
}

/// mu-kgu.4 — with a real policy but a threshold set high enough that
/// the rope is well below, the dispatch MUST be skipped and no
/// `CompactionAssembly` event fires.
#[tokio::test]
async fn kgu4_evict_half_policy_does_not_fire_when_threshold_not_crossed() {
    let inner = MockProvider::new(vec![vec![
        ProviderEvent::TextDelta("hi".into()),
        ProviderEvent::Done(assistant_text("hi")),
    ]]);
    let provider: Arc<dyn Provider> = Arc::new(MockProviderWithCompaction {
        inner,
        policy: Arc::new(EvictHalfPolicy),
    });
    let config = AgentConfig {
        compaction_threshold: Some(1_000_000),
        compaction_policy_override: None,
        ..AgentConfig::default()
    };
    let (loop_, events_rx) = spawn_loop_with_provider(provider, config);
    loop_
        .send(AgentInput::UserMessage(user_msg("hi"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let outcome = loop_.join().await;
    let events = events_handle.await.expect("events drain");

    assert_eq!(outcome, Outcome::Done(StopReason::EndTurn));
    let compaction_seen = events
        .iter()
        .any(|e| matches!(e, AgentEvent::CompactionAssembly { .. }));
    assert!(
        !compaction_seen,
        "threshold not crossed → no CompactionAssembly even with a real policy; \
         saw {:?}",
        events.iter().map(kind).collect::<Vec<_>>(),
    );
}

/// mu-ub6q: the compaction trigger reserves `max_output_tokens` of
/// headroom below the soft limit. Holding the threshold and the message
/// fixed and varying ONLY the reservation isolates the effect: a
/// sub-threshold input that does not trigger on its own DOES trigger
/// once enough output budget is reserved (effective threshold =
/// `soft_limit - max_output_tokens`). This is the fix for a soft limit
/// pinned at the model's window, where the input-only trigger is
/// unreachable and compaction otherwise never fires.
#[tokio::test]
async fn ub6q_max_output_headroom_lowers_effective_trigger() {
    // Fresh loop driving EvictHalfPolicy with the given output
    // reservation; returns the number of CompactionAssembly events.
    async fn fired_count(max_output_tokens: usize) -> usize {
        let inner = MockProvider::new(vec![vec![
            ProviderEvent::TextDelta("hi".into()),
            ProviderEvent::Done(assistant_text("hi")),
        ]]);
        let provider: Arc<dyn Provider> = Arc::new(MockProviderWithCompaction {
            inner,
            policy: Arc::new(EvictHalfPolicy),
        });
        // First-call predicted total = rope estimate + the ~8K
        // structural-overhead constant ⇒ ~8K for this short message:
        // comfortably under the 12_000 threshold (no input-only trigger)
        // but over 6_000 (the effective threshold once 6_000 of output
        // headroom is reserved). 6_000 == threshold/2, so the clamp is a
        // no-op here — this isolates the headroom effect, not the clamp.
        let config = AgentConfig {
            compaction_threshold: Some(12_000),
            max_output_tokens,
            compaction_policy_override: None,
            ..AgentConfig::default()
        };
        let (loop_, events_rx) = spawn_loop_with_provider(provider, config);
        loop_
            .send(AgentInput::UserMessage(
                user_msg("a short user message, well under the raw threshold"),
                None,
                None,
            ))
            .await
            .expect("send");
        let events_handle = tokio::spawn(collect_events(events_rx));
        let outcome = loop_.join().await;
        let events = events_handle.await.expect("events drain");
        assert_eq!(outcome, Outcome::Done(StopReason::EndTurn));
        events
            .iter()
            .filter(|e| matches!(e, AgentEvent::CompactionAssembly { .. }))
            .count()
    }

    // No reservation: input (~8K) is below the 12_000 threshold.
    assert_eq!(
        fired_count(0).await,
        0,
        "without output headroom, a sub-threshold input must not trigger compaction"
    );
    // Reserve 6_000: effective threshold = 6_000 < predicted input (~8K).
    assert_eq!(
        fired_count(6_000).await,
        1,
        "reserving max_output_tokens lowers the effective trigger so compaction fires"
    );
}

/// mu-ub6q: a mid-session model switch re-reserves the new model's
/// output budget. `SwitchProvider` carries `max_output_tokens`; the loop
/// updates its live reservation so the effective compaction trigger
/// tracks the model now in force (the soft limit already updates live
/// the same way). Creation-time reservation is 0; only the switch sets
/// it, so the contrast isolates the switch path.
#[tokio::test]
async fn ub6q_switch_provider_updates_output_reservation() {
    async fn fired_after_switch(switch_max_output: usize) -> usize {
        // The initial provider is replaced before any turn runs.
        let initial = MockProvider::new(vec![vec![
            ProviderEvent::TextDelta("init".into()),
            ProviderEvent::Done(assistant_text("init")),
        ]]);
        let initial_provider: Arc<dyn Provider> = Arc::new(MockProviderWithCompaction {
            inner: initial,
            policy: Arc::new(EvictHalfPolicy),
        });
        // The post-switch provider handles the one turn.
        let switched = MockProvider::new(vec![vec![
            ProviderEvent::TextDelta("hi".into()),
            ProviderEvent::Done(assistant_text("hi")),
        ]]);
        let switched_provider: Arc<dyn Provider> = Arc::new(MockProviderWithCompaction {
            inner: switched,
            policy: Arc::new(EvictHalfPolicy),
        });
        let config = AgentConfig {
            compaction_threshold: Some(12_000),
            max_output_tokens: 0, // only the switch sets a reservation
            compaction_policy_override: None,
            ..AgentConfig::default()
        };
        let (loop_, events_rx) = spawn_loop_with_provider(initial_provider, config);
        // The switch (processed before the queued turn) sets the
        // reservation; the turn then runs under the switched provider.
        loop_
            .send(AgentInput::SwitchProvider {
                provider: switched_provider,
                provider_kind: Arc::from("faux"),
                model: Arc::from("faux"),
                max_output_tokens: switch_max_output,
                // 0 ⇒ keep the config threshold (12_000); this test
                // isolates the output-reservation half of the switch.
                context_soft_limit: 0,
                context_hard_limit: 0,
            })
            .await
            .expect("send switch");
        loop_
            .send(AgentInput::UserMessage(
                user_msg("a short user message, well under the raw threshold"),
                None,
                None,
            ))
            .await
            .expect("send msg");
        let events_handle = tokio::spawn(collect_events(events_rx));
        let outcome = loop_.join().await;
        let events = events_handle.await.expect("events drain");
        assert_eq!(outcome, Outcome::Done(StopReason::EndTurn));
        events
            .iter()
            .filter(|e| matches!(e, AgentEvent::CompactionAssembly { .. }))
            .count()
    }

    // Switch reserves nothing → input (~8K) is below the 12K threshold.
    assert_eq!(
        fired_after_switch(0).await,
        0,
        "a switch carrying no output reservation leaves the input-only trigger (no compaction)"
    );
    // Switch reserves 6K (== threshold/2) → effective 6K < predicted (~8K).
    assert_eq!(
        fired_after_switch(6_000).await,
        1,
        "the switch's max_output_tokens reaches the trigger (compaction fires)"
    );
}

/// mu-ub6q: a model switch also re-applies the new model's soft limit
/// (the other half of the effective trigger), stored to the live atomic
/// in the SAME handler as the reservation — so the two move together and
/// a queued turn can't pair a new reservation with the old soft limit.
/// Creation threshold is huge; only the switch's soft limit can bring
/// compaction within reach. Without the in-handler store the live atomic
/// stays 0 and the loop falls back to the (huge) config threshold, so the
/// 5K case would not fire — i.e. this asserts the store, with teeth.
#[tokio::test]
async fn ub6q_switch_provider_updates_soft_limit() {
    async fn fired_after_switch(switch_soft: u64) -> usize {
        let initial = MockProvider::new(vec![vec![
            ProviderEvent::TextDelta("init".into()),
            ProviderEvent::Done(assistant_text("init")),
        ]]);
        let initial_provider: Arc<dyn Provider> = Arc::new(MockProviderWithCompaction {
            inner: initial,
            policy: Arc::new(EvictHalfPolicy),
        });
        let switched = MockProvider::new(vec![vec![
            ProviderEvent::TextDelta("hi".into()),
            ProviderEvent::Done(assistant_text("hi")),
        ]]);
        let switched_provider: Arc<dyn Provider> = Arc::new(MockProviderWithCompaction {
            inner: switched,
            policy: Arc::new(EvictHalfPolicy),
        });
        // Huge creation threshold + no reservation: nothing fires on its
        // own; only the switch's soft limit can lower the live trigger.
        let config = AgentConfig {
            compaction_threshold: Some(1_000_000),
            max_output_tokens: 0,
            compaction_policy_override: None,
            ..AgentConfig::default()
        };
        let (loop_, events_rx) = spawn_loop_with_provider(initial_provider, config);
        loop_
            .send(AgentInput::SwitchProvider {
                provider: switched_provider,
                provider_kind: Arc::from("faux"),
                model: Arc::from("faux"),
                max_output_tokens: 0,
                context_soft_limit: switch_soft,
                context_hard_limit: 0,
            })
            .await
            .expect("send switch");
        loop_
            .send(AgentInput::UserMessage(
                user_msg("a short user message, well under the raw threshold"),
                None,
                None,
            ))
            .await
            .expect("send msg");
        let events_handle = tokio::spawn(collect_events(events_rx));
        let outcome = loop_.join().await;
        let events = events_handle.await.expect("events drain");
        assert_eq!(outcome, Outcome::Done(StopReason::EndTurn));
        events
            .iter()
            .filter(|e| matches!(e, AgentEvent::CompactionAssembly { .. }))
            .count()
    }

    // Switch to a large soft limit → predicted (~8K) far below → no fire.
    assert_eq!(
        fired_after_switch(1_000_000).await,
        0,
        "a switch to a large soft limit leaves the input below the trigger"
    );
    // Switch to a small soft limit (5K) → predicted (~8K) above → fires.
    assert_eq!(
        fired_after_switch(5_000).await,
        1,
        "the switch's context_soft_limit reaches the live trigger (compaction fires)"
    );
}

/// mu-ub6q: a model whose output budget rivals or exceeds its window —
/// real today for ollama qwen/glm, where max_output == context — must not
/// zero the input budget. The reservation is clamped to the compaction
/// target (threshold/2), so the effective trigger stays > 0 and a small
/// input does NOT force perpetual compaction. Unclamped, the effective
/// threshold would be 0 and the ~8K input below would compact — i.e. this
/// asserts the clamp, with teeth.
#[tokio::test]
async fn ub6q_oversized_max_output_does_not_zero_the_budget() {
    let inner = MockProvider::new(vec![vec![
        ProviderEvent::TextDelta("hi".into()),
        ProviderEvent::Done(assistant_text("hi")),
    ]]);
    let provider: Arc<dyn Provider> = Arc::new(MockProviderWithCompaction {
        inner,
        policy: Arc::new(EvictHalfPolicy),
    });
    // max_output (1M) far exceeds the threshold (20K). Unclamped,
    // effective_threshold = 0 and ANY input compacts; clamped at
    // threshold/2 = 10K, the ~8K predicted input stays under it.
    let config = AgentConfig {
        compaction_threshold: Some(20_000),
        max_output_tokens: 1_000_000,
        compaction_policy_override: None,
        ..AgentConfig::default()
    };
    let (loop_, events_rx) = spawn_loop_with_provider(provider, config);
    loop_
        .send(AgentInput::UserMessage(
            user_msg("a short message, comfortably under threshold/2"),
            None,
            None,
        ))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let outcome = loop_.join().await;
    let events = events_handle.await.expect("events drain");
    assert_eq!(outcome, Outcome::Done(StopReason::EndTurn));
    let fired = events
        .iter()
        .filter(|e| matches!(e, AgentEvent::CompactionAssembly { .. }))
        .count();
    assert_eq!(
        fired, 0,
        "clamped reservation keeps the effective threshold > 0; a small input must not compact"
    );
}

/// mu-8bkf proof test — HashAndSummaryPolicy (with KeepHalfJudge canned judge,
/// no model spend) fires a CompactionAssembly with policy_id matching
/// HashAndSummaryPolicy::policy_label() == DEFAULT_POLICY_ID.
///
/// Uses compaction_policy_override so the test bypasses the serve path's
/// resolve_compaction_policy and directly exercises the loop's compaction
/// dispatch with the wired policy type.  The serve-path selector arm
/// is tested separately in mu_coding::serve::handlers::session::tests.
///
/// Two-turn structure (mu-8bkf fix-round): HashAndSummaryPolicy.is_async()==true,
/// so the loop SPAWNS the compact() call as a background task in turn 1 and
/// only picks up the CompactionAssembly result at the START of turn 2 via
/// bg_compaction.try_take().  A single-turn test can therefore never observe
/// the event.  We drive two turns by watching for TurnEnd on the event stream
/// and only then sending the second UserMessage, guaranteeing it arrives after
/// the loop has gone back to blocking recv (i.e., truly a separate turn).
/// KeepHalfJudge is pure-CPU / synchronous, so the background tokio task
/// completes well before the loop begins turn 2.
#[tokio::test]
async fn mu_8bkf_hash_and_summary_policy_fires_compaction_assembly_with_correct_policy_id() {
    use crate::context::compaction::bench::KeepHalfJudge;
    use crate::context::compaction::hash_summary::{HashAndSummaryPolicy, DEFAULT_POLICY_ID};

    let judge = Arc::new(KeepHalfJudge::new());
    let hash_and_summary: Arc<dyn crate::context::CompactionPolicy> =
        Arc::new(HashAndSummaryPolicy::new(judge));

    // Two scripted responses: turn 1 triggers bg compaction; turn 2 picks
    // it up and fires CompactionAssembly before calling the provider.
    let inner = MockProvider::new(vec![
        vec![
            ProviderEvent::TextDelta("response one".into()),
            ProviderEvent::Done(assistant_text("response one")),
        ],
        vec![
            ProviderEvent::TextDelta("response two".into()),
            ProviderEvent::Done(assistant_text("response two")),
        ],
    ]);
    let provider: Arc<dyn Provider> = Arc::new(MockProviderWithCompaction {
        inner,
        // MockProviderWithCompaction.compaction_policy() drives the label
        // returned by the loop's try_take() path (line ~1034 of loop_/mod.rs:
        // `provider.compaction_policy().policy_label()`).  Wire the same
        // hash_and_summary so that path also returns DEFAULT_POLICY_ID.
        policy: Arc::clone(&hash_and_summary),
    });

    let config = AgentConfig {
        // Threshold of 1 token → any non-empty rope crosses it immediately.
        compaction_threshold: Some(1),
        compaction_policy_override: Some(Arc::clone(&hash_and_summary)),
        ..AgentConfig::default()
    };

    let (events_tx, events_rx) = mpsc::channel(64);
    let approvals: PendingApprovals = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let capability: SessionCapability = Arc::new(Mutex::new(crate::capability::Capability::root()));
    let loop_ = loop_with(
        provider,
        Arc::from("faux"),
        Arc::from("faux"),
        vec![],
        config,
        events_tx,
        approvals,
        capability,
    );

    // Send message 1 immediately.
    loop_
        .send(AgentInput::UserMessage(
            user_msg(
                "first message: long enough to guarantee at least one token and trigger compaction",
            ),
            None,
            None,
        ))
        .await
        .expect("send first");

    // Spawn a task that watches the event stream for TurnEnd (turn 1
    // complete) and then sends message 2 on the loop's input channel.
    // This ensures message 2 arrives AFTER the loop has returned to
    // blocking recv — guaranteeing a genuine second turn.
    let loop_tx = loop_.sender();
    let watcher = tokio::spawn(async move {
        let mut rx = events_rx;
        let mut events = Vec::new();
        let mut loop_tx_opt = Some(loop_tx);
        while let Some(e) = rx.recv().await {
            if let Some(tx) = loop_tx_opt.take() {
                if matches!(e, AgentEvent::TurnEnd) {
                    // Turn 1 is done; send message 2, then DROP the sender
                    // so the loop sees channel-close after processing msg 2.
                    let _ = tx
                        .send(AgentInput::UserMessage(
                            user_msg("second message: turn 2 picks up bg compaction"),
                            None,
                            None,
                        ))
                        .await;
                    // tx is dropped here — loop_tx_opt.take() consumed it.
                } else {
                    // TurnEnd not yet; put the sender back.
                    loop_tx_opt = Some(tx);
                }
            }
            events.push(e);
        }
        events
    });

    let outcome = timeout(Duration::from_secs(5), loop_.join())
        .await
        .expect("loop did not complete within 5 seconds");
    let events = watcher.await.expect("watcher drain");

    assert_eq!(outcome, Outcome::Done(StopReason::EndTurn));

    // Turn 2 must have picked up the bg compaction result and emitted
    // CompactionAssembly.  Collect all such events — we expect at least one.
    let compaction_events: Vec<&AgentEvent> = events
        .iter()
        .filter(|e| matches!(e, AgentEvent::CompactionAssembly { .. }))
        .collect();

    assert!(
        !compaction_events.is_empty(),
        "expected at least one CompactionAssembly event after two turns with \
         HashAndSummaryPolicy+threshold=1; saw zero.  Events: {:?}",
        events.iter().map(kind).collect::<Vec<_>>(),
    );

    for ev in &compaction_events {
        if let AgentEvent::CompactionAssembly { policy_id, .. } = ev {
            assert_eq!(
                policy_id.as_str(),
                DEFAULT_POLICY_ID,
                "CompactionAssembly policy_id must match HashAndSummaryPolicy::policy_label()"
            );
        }
    }

    // The policy_label static value must match the constant.
    assert_eq!(
        hash_and_summary.policy_label(),
        DEFAULT_POLICY_ID,
        "HashAndSummaryPolicy::policy_label() must equal DEFAULT_POLICY_ID"
    );
}

// ============================================================================
// mu-yqeq.8 Phase D smoke test
//
// Spec mu-044 §"Phase D end-to-end smoke test" calls for a recorded
// fixture-driven smoke covering the behavioral surface of the
// cutover. The recorded-fixture path is deferred (filed as a
// follow-up bead — no fixture infrastructure in-tree yet); this
// inline smoke covers the spec's core requirement: confirm the
// agent loop now invokes provider.stream with MessageInput::Projected
// (not Legacy), and that the structural decisions of a tool-call
// round-trip survive the cutover.
// ============================================================================

/// A Provider wrapper that records the MessageInput variant + a
/// structural snapshot of each stream() call's input. Otherwise
/// behaves like MockProvider — pops scripted events from a queue.
struct RecordingProvider {
    responses: Mutex<VecDeque<Vec<ProviderEvent>>>,
    records: Arc<Mutex<Vec<InputRecord>>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum InputVariant {
    Legacy,
    Projected,
}

#[derive(Debug, Clone)]
struct InputRecord {
    variant: InputVariant,
    /// Number of messages in the projection (or legacy slice).
    message_count: usize,
    /// Full legacy snapshot when available; tests that assert provider protocol
    /// validity use default legacy routing.
    messages: Vec<AgentMessage>,
    provider_contents: Vec<String>,
    /// First five source span ids in the projection — a structural
    /// fingerprint that catches reshape regressions.
    first_span_ids: Vec<String>,
    /// All source span ids for protocol-ordering assertions whose target may
    /// legitimately fall beyond the structural fingerprint above.
    all_span_ids: Vec<String>,
    /// mu-vcbm: the per-call effort the loop passed to `stream()`.
    effort: Option<String>,
}

impl RecordingProvider {
    fn new(responses: Vec<Vec<ProviderEvent>>) -> (Arc<Self>, Arc<Mutex<Vec<InputRecord>>>) {
        let records = Arc::new(Mutex::new(Vec::new()));
        let provider = Arc::new(Self {
            responses: Mutex::new(responses.into_iter().collect()),
            records: records.clone(),
        });
        (provider, records)
    }
}

#[async_trait]
impl Provider for RecordingProvider {
    async fn stream(
        &self,
        _system_prompt: Option<&str>,
        effort: Option<&str>,
        input: MessageInput<'_>,
        _tools: &[ToolSpec],
        _cancel_rx: oneshot::Receiver<()>,
    ) -> Result<BoxStream<'static, ProviderEvent>, ProviderError> {
        let effort = effort.map(str::to_owned);
        let record = match input {
            MessageInput::Legacy(msgs) => InputRecord {
                variant: InputVariant::Legacy,
                message_count: msgs.len(),
                messages: msgs.to_vec(),
                provider_contents: Vec::new(),
                first_span_ids: Vec::new(),
                all_span_ids: Vec::new(),
                effort,
            },
            MessageInput::Projected(pmsgs) => InputRecord {
                variant: InputVariant::Projected,
                message_count: pmsgs.messages.len(),
                messages: Vec::new(),
                provider_contents: pmsgs
                    .messages
                    .iter()
                    .map(|m| m.content().to_owned())
                    .collect(),
                first_span_ids: pmsgs
                    .messages
                    .iter()
                    .take(5)
                    .filter_map(|m| m.source_span_ids().first().map(|s| s.as_ref().to_string()))
                    .collect(),
                all_span_ids: pmsgs
                    .messages
                    .iter()
                    .flat_map(|m| m.source_span_ids().iter().map(|s| s.as_ref().to_string()))
                    .collect(),
                effort,
            },
        };
        self.records.lock().expect("records mutex").push(record);

        let chunk = self.responses.lock().expect("mutex poisoned").pop_front();
        Ok(Box::pin(stream::iter(chunk.unwrap_or_default())))
    }
}

/// mu-yqeq.8: a tool-call round-trip survives the cutover. Two
/// provider calls fire (assistant tool-call → tool result → assistant
/// text); BOTH receive MessageInput::Projected (not Legacy), and the
/// projection's structural shape grows by exactly the expected number
/// of new spans between turns (one for each new AgentMessage). This
/// is the inline-fixture stand-in for the recorded-smoke acceptance
/// in spec mu-044 §"Phase D end-to-end smoke test".
#[tokio::test]
async fn yqeq8_phase_d_smoke_tool_call_round_trip_uses_projected_path() {
    let (provider, records) = RecordingProvider::new(vec![
        // Turn 1: assistant calls a tool.
        vec![ProviderEvent::Done(assistant_tool_call(
            "t1",
            "echo",
            json!({"x": 1}),
        ))],
        // Turn 2: assistant text → end.
        vec![
            ProviderEvent::TextDelta("done".into()),
            ProviderEvent::Done(assistant_text("done")),
        ],
    ]);
    let tools = vec![MockTool::ok("echo", "echoed")];
    let tools_arc: Vec<Arc<dyn Tool>> = tools
        .into_iter()
        .map(|t| Arc::new(t) as Arc<dyn Tool>)
        .collect();
    let (events_tx, events_rx) = mpsc::channel(64);
    let approvals: PendingApprovals = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let capability: SessionCapability = Arc::new(Mutex::new(crate::capability::Capability::root()));
    let loop_ = loop_with(
        provider as Arc<dyn Provider>,
        Arc::from("faux"),
        Arc::from("faux"),
        tools_arc,
        AgentConfig::default(),
        events_tx,
        approvals,
        capability,
    );

    loop_
        .send(AgentInput::UserMessage(
            user_msg("call the tool"),
            None,
            None,
        ))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let outcome = loop_.join().await;
    let _events = events_handle.await.expect("events drain");

    assert_eq!(outcome, Outcome::Done(StopReason::EndTurn));

    let records = records.lock().expect("records mutex").clone();

    // Both provider calls fired (one per turn).
    assert_eq!(
        records.len(),
        2,
        "expected exactly 2 provider calls (assistant tool-call + assistant text)",
    );

    // EVERY call received MessageInput::Projected — the Phase D
    // cutover invariant.
    for (i, rec) in records.iter().enumerate() {
        assert_eq!(
            rec.variant,
            InputVariant::Projected,
            "provider call {i}: expected MessageInput::Projected, got {:?}",
            rec.variant,
        );
    }

    // Turn 1 projection: tool-schema span + user message → 2 spans.
    // assemble_rope inserts a span per ToolSpec before the message
    // spans (mu-ktq); the "echo" tool spec becomes "tool-schema:echo".
    assert_eq!(
        records[0].message_count, 2,
        "turn 1 projection should carry tool-schema(echo) + user message",
    );
    assert_eq!(
        records[0].first_span_ids,
        vec!["tool-schema:echo", "msg-0-user"],
    );

    // Turn 2 projection: tool-schema + user + assistant(tool_call) +
    // tool_result → 4 spans. Assemble_rope appends each new
    // AgentMessage as a span with id `msg-{idx}-{kind}`; tool-result
    // spans carry the call_id in the id (`msg-{idx}-tool-result:{call_id}`).
    assert_eq!(
        records[1].message_count, 4,
        "turn 2 projection should carry the tool-call round-trip context",
    );
    assert_eq!(
        records[1].first_span_ids,
        vec![
            "tool-schema:echo",
            "msg-0-user",
            "msg-1-assistant",
            "msg-2-tool-result:t1",
        ],
    );
}

// =============================================================================
// mu-vcbm: per-turn reasoning effort threads the loop → Provider::stream
// =============================================================================

/// One scripted text-only turn, run to completion via the standard
/// send → join → drain harness.
fn effort_loop(
    provider: Arc<dyn Provider>,
    config: AgentConfig,
    events_tx: mpsc::Sender<AgentEvent>,
) -> AgentLoop {
    let approvals: PendingApprovals = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let capability: SessionCapability = Arc::new(Mutex::new(crate::capability::Capability::root()));
    loop_with(
        provider,
        Arc::from("faux"),
        Arc::from("faux"),
        Vec::<Arc<dyn Tool>>::new(),
        config,
        events_tx,
        approvals,
        capability,
    )
}

fn one_text_turn() -> Vec<Vec<ProviderEvent>> {
    vec![vec![
        ProviderEvent::TextDelta("ok".into()),
        ProviderEvent::Done(assistant_text("ok")),
    ]]
}

/// The launch-time effort default (`AgentConfig::effort`) seeds the
/// session's standing effort and reaches `Provider::stream` when the ask
/// carries no per-turn override.
#[tokio::test]
async fn vcbm_launch_default_effort_reaches_stream() {
    let (provider, records) = RecordingProvider::new(one_text_turn());
    let (events_tx, events_rx) = mpsc::channel(64);
    let loop_ = effort_loop(
        provider as Arc<dyn Provider>,
        AgentConfig {
            effort: Some(Arc::from("high")),
            ..AgentConfig::default()
        },
        events_tx,
    );

    // No per-turn effort on the ask → the launch default stands.
    loop_
        .send(AgentInput::UserMessage(user_msg("hi"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let outcome = loop_.join().await;
    let _ = events_handle.await.expect("events drain");

    assert_eq!(outcome, Outcome::Done(StopReason::EndTurn));
    let records = records.lock().expect("records mutex").clone();
    assert_eq!(records.len(), 1);
    assert_eq!(
        records[0].effort.as_deref(),
        Some("high"),
        "launch-default effort should reach the provider when the ask omits one",
    );
}

/// A per-turn `/effort` change carried on the ask (the UserMessage's
/// third field) overrides the launch default for that turn.
#[tokio::test]
async fn vcbm_per_turn_effort_overrides_launch_default() {
    let (provider, records) = RecordingProvider::new(one_text_turn());
    let (events_tx, events_rx) = mpsc::channel(64);
    let loop_ = effort_loop(
        provider as Arc<dyn Provider>,
        AgentConfig {
            effort: Some(Arc::from("high")),
            ..AgentConfig::default()
        },
        events_tx,
    );

    // The ask carries effort=max → it wins over the launch default.
    loop_
        .send(AgentInput::UserMessage(
            user_msg("go deep"),
            None,
            Some(Arc::from("max")),
        ))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let outcome = loop_.join().await;
    let _ = events_handle.await.expect("events drain");

    assert_eq!(outcome, Outcome::Done(StopReason::EndTurn));
    let records = records.lock().expect("records mutex").clone();
    assert_eq!(records.len(), 1);
    assert_eq!(
        records[0].effort.as_deref(),
        Some("max"),
        "per-turn /effort should override the launch default",
    );
}

// =============================================================================
// mu-wsgx: feedback-predictor compaction trigger
// =============================================================================
//
// The raw renderer estimate ran ~15% low on Anthropic (uncounted
// request framing + chars/4 vs BPE), so the 150K trigger fired at
// ~176K actual provider tokens. The trigger measure is now
// `predicted_prompt_total`: the provider's exact reported total for
// the previous call plus the renderer-estimate delta of new spans.

#[test]
fn wsgx_predictor_without_anchor_is_estimate_plus_overhead() {
    assert_eq!(
        predicted_prompt_total(None, 10_000),
        10_000 + ESTIMATE_FALLBACK_OVERHEAD_TOKENS
    );
}

#[test]
fn wsgx_predictor_anchors_on_actual_plus_delta() {
    let anchor = FeedbackAnchor {
        actual_prompt_total: 170_000,
        rope_estimate: 150_000,
    };
    // 2K of new spans since the anchor call → actual + 2K.
    assert_eq!(predicted_prompt_total(Some(&anchor), 152_000), 172_000);
    // Unchanged rope → exactly the provider's number.
    assert_eq!(predicted_prompt_total(Some(&anchor), 150_000), 170_000);
}

#[test]
fn wsgx_predictor_shrunk_rope_falls_back_to_estimate() {
    // A compaction landed between calls: the rope now estimates BELOW
    // the anchor's estimate, so the anchor's (pre-compaction) actual
    // would over-predict and re-trigger a compaction storm. Fall back.
    let anchor = FeedbackAnchor {
        actual_prompt_total: 170_000,
        rope_estimate: 150_000,
    };
    assert_eq!(
        predicted_prompt_total(Some(&anchor), 80_000),
        80_000 + ESTIMATE_FALLBACK_OVERHEAD_TOKENS
    );
}

/// End-to-end: provider-reported usage drives the trigger. Call 1's
/// response reports a 200K prompt total (way above the tiny rope's
/// raw estimate). The tool follow-up call must therefore cross the
/// 150K threshold and fire compaction — even though the raw estimate
/// never gets anywhere near it. Raw-estimate triggering would NEVER
/// fire here; only the feedback anchor can.
#[tokio::test]
async fn wsgx_provider_feedback_triggers_compaction_raw_estimate_would_not() {
    let mut call1 = assistant_tool_call("c1", "echo", serde_json::json!({}));
    call1.usage = Some(Usage {
        input_tokens: 200_000,
        output_tokens: 5,
        ..Default::default()
    });
    let inner = MockProvider::new(vec![
        vec![ProviderEvent::Done(call1)],
        vec![
            ProviderEvent::TextDelta("done".into()),
            ProviderEvent::Done(assistant_text("done")),
        ],
    ]);
    let provider: Arc<dyn Provider> = Arc::new(MockProviderWithCompaction {
        inner,
        policy: Arc::new(EvictHalfPolicy),
    });
    let config = AgentConfig {
        compaction_threshold: Some(150_000),
        ..AgentConfig::default()
    };

    let (events_tx, events_rx) = mpsc::channel(64);
    let approvals: PendingApprovals = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let capability: SessionCapability = Arc::new(Mutex::new(crate::capability::Capability::root()));
    let tools: Vec<Arc<dyn Tool>> = vec![Arc::new(MockTool::ok("echo", "echoed"))];
    let loop_ = loop_with(
        provider,
        Arc::from("faux"),
        Arc::from("faux"),
        tools,
        config,
        events_tx,
        approvals,
        capability,
    );

    loop_
        .send(AgentInput::UserMessage(
            user_msg("use the tool"),
            None,
            None,
        ))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let outcome = loop_.join().await;
    let events = events_handle.await.expect("events drain");

    assert_eq!(outcome, Outcome::Done(StopReason::EndTurn));

    let compactions: Vec<u32> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::CompactionAssembly { model_call_id, .. } => Some(*model_call_id),
            _ => None,
        })
        .collect();
    assert_eq!(
        compactions,
        vec![2],
        "exactly one compaction, on the tool follow-up call, anchored \
         on call 1's 200K reported prompt total; events: {:?}",
        events.iter().map(kind).collect::<Vec<_>>(),
    );
}

// ============================================================================
// mu-036 Phase C (mu-7zn): schedule_wakeup + RunMode::Sleeping
// ============================================================================
//
// These exercise the agent loop's wakeup-parking path driven by
// AgentInput::ScheduleWakeup. They verify the spec's Wake-up tests:
//   - parks the session and resumes the autonomous run at iteration N+1
//     with the wake reason as that iteration's motivation (INV-5/INV-6)
//   - no provider call fires before the park (the iteration that chose
//     to sleep does no model work)
//   - bounds are re-checked on wake: a session that slept past
//     max_wall_clock_ms terminates with WallClockExpired instead of
//     resuming (INV-2/INV-5)
//   - schedule_wakeup outside autonomous mode is declined with a
//     warning callout rather than improvising a new semantic

fn autonomy_allowed_wakeup(
    max_iter: u32,
    max_wall_clock_ms: u64,
) -> crate::capability::AutonomyCapability {
    crate::capability::AutonomyCapability::Allowed {
        max_iterations: max_iter,
        max_wall_clock_ms,
        max_total_tool_calls_in_autonomy: 100,
        allow_schedule_wakeup: true,
        allow_delegate_grader: false,
    }
}

fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Drain events, holding the loop alive, until `AutonomousTerminated`
/// (inclusive) or the events channel closes. Keeping the loop's input
/// sender alive is what lets the in-flight `schedule_wakeup` sleep fire
/// naturally rather than being interrupted by channel-close.
async fn collect_until_terminated(rx: &mut mpsc::Receiver<AgentEvent>) -> Vec<AgentEvent> {
    let mut events = Vec::new();
    while let Some(ev) = rx.recv().await {
        let stop = matches!(ev, AgentEvent::AutonomousTerminated { .. });
        events.push(ev);
        if stop {
            break;
        }
    }
    events
}

/// C-1: schedule_wakeup parks the autonomous loop and resumes at N+1.
///
/// Capability allows wakeup, max_iterations: 2, generous wall-clock.
/// Iteration 1 immediately schedules a short wakeup (before any model
/// call). The loop brackets iteration 1 with a Completed, emits
/// AutonomousScheduledWakeup, parks on a real (short) sleep, then wakes
/// and resumes at iteration 2 with the wake reason as the motivation.
/// Iteration 2 runs the provider once and the run terminates at the
/// iteration cap.
#[tokio::test]
async fn c1_schedule_wakeup_parks_and_resumes_at_n_plus_1() {
    let provider = MockProvider::forever(vec![ProviderEvent::Done(assistant_text("working"))]);
    let (loop_, mut events_rx) = spawn_loop_with_autonomy(
        provider,
        vec![],
        AgentConfig::default(),
        autonomy_allowed_wakeup(2, 60_000),
    );

    loop_
        .send(AgentInput::StartAutonomous {
            goal: "watch then continue".to_owned(),
            options: crate::protocol::AutonomyOptions::default(),
        })
        .await
        .expect("send start");
    let wake_at = now_unix_ms() + 50;
    let reason = "recheck CI status".to_owned();
    loop_
        .send(AgentInput::ScheduleWakeup {
            wake_at_unix_ms: wake_at,
            reason: reason.clone(),
        })
        .await
        .expect("send wakeup");

    let events = timeout(
        Duration::from_secs(5),
        collect_until_terminated(&mut events_rx),
    )
    .await
    .expect("loop terminated within timeout");
    drop(loop_);

    let kinds: Vec<&str> = events.iter().map(kind).collect();

    // Exactly one park marker.
    let wakeups: Vec<&AgentEvent> = events
        .iter()
        .filter(|e| matches!(e, AgentEvent::AutonomousScheduledWakeup { .. }))
        .collect();
    assert_eq!(
        wakeups.len(),
        1,
        "expected one scheduled-wakeup; got {kinds:?}"
    );
    match wakeups[0] {
        AgentEvent::AutonomousScheduledWakeup {
            wake_at_unix_ms,
            reason: r,
        } => {
            assert_eq!(*wake_at_unix_ms, wake_at, "wake time round-trips");
            assert_eq!(r, &reason, "wake reason round-trips");
        }
        other => panic!("unexpected: {other:?}"),
    }

    // Two iteration starts; the second's motivation is the wake reason.
    let starts: Vec<&AgentEvent> = events
        .iter()
        .filter(|e| matches!(e, AgentEvent::AutonomousIterationStarted { .. }))
        .collect();
    assert_eq!(
        starts.len(),
        2,
        "expected 2 iteration starts; got {kinds:?}"
    );
    match starts[1] {
        AgentEvent::AutonomousIterationStarted {
            iteration,
            motivation,
        } => {
            assert_eq!(*iteration, 2, "resumes at iteration 2");
            assert_eq!(
                motivation, &reason,
                "wake reason becomes iteration 2's motivation"
            );
        }
        other => panic!("unexpected: {other:?}"),
    }

    // INV-6: iteration 1 is bracketed with a Completed before the park.
    let completes: Vec<&AgentEvent> = events
        .iter()
        .filter(|e| matches!(e, AgentEvent::AutonomousIterationCompleted { .. }))
        .collect();
    assert!(
        completes.len() >= 2,
        "both iterations completed; got {kinds:?}"
    );

    // INV-5 proxy: no provider call (TurnStart) fires before the park —
    // the iteration that scheduled the wakeup did no model work.
    let wakeup_idx = kinds
        .iter()
        .position(|k| *k == "autonomous_scheduled_wakeup")
        .expect("scheduled wakeup present");
    let first_turn_idx = kinds.iter().position(|k| *k == "turn_start");
    if let Some(turn_idx) = first_turn_idx {
        assert!(
            turn_idx > wakeup_idx,
            "first provider TurnStart must come AFTER the park (no model \
             work during the sleeping iteration); kinds={kinds:?}"
        );
    }

    // Ordering: park marker precedes the resumed iteration's start.
    let second_start_idx = kinds
        .iter()
        .enumerate()
        .filter(|(_, k)| **k == "autonomous_iteration_started")
        .map(|(i, _)| i)
        .nth(1)
        .expect("two iteration starts");
    assert!(
        wakeup_idx < second_start_idx,
        "scheduled wakeup precedes the resumed iteration start; kinds={kinds:?}"
    );

    // INV-7: terminates at the iteration cap, and that is the last
    // autonomy-namespace event.
    let last = last_autonomy_event(&events).expect("at least one autonomy event");
    match last {
        AgentEvent::AutonomousTerminated { reason } => assert!(
            matches!(reason, AutonomousTerminationReason::IterationCap),
            "expected IterationCap, got {reason:?}"
        ),
        other => panic!("INV-7: last autonomy event must be terminate; got {other:?}"),
    }
}

/// C-2: bounds are re-checked on wake — a session that sleeps past
/// max_wall_clock_ms terminates with WallClockExpired instead of
/// resuming. With max_wall_clock_ms: 1 and a ~50ms sleep, the wake-time
/// bound check trips before iteration 2 ever starts.
#[tokio::test]
async fn c2_wakeup_past_wall_clock_terminates_on_wake() {
    let provider = MockProvider::forever(vec![ProviderEvent::Done(assistant_text("working"))]);
    let (loop_, mut events_rx) = spawn_loop_with_autonomy(
        provider,
        vec![],
        AgentConfig::default(),
        autonomy_allowed_wakeup(10, 1),
    );

    loop_
        .send(AgentInput::StartAutonomous {
            goal: "sleep past the wall clock".to_owned(),
            options: crate::protocol::AutonomyOptions::default(),
        })
        .await
        .expect("send start");
    loop_
        .send(AgentInput::ScheduleWakeup {
            wake_at_unix_ms: now_unix_ms() + 50,
            reason: "should never resume".to_owned(),
        })
        .await
        .expect("send wakeup");

    let events = timeout(
        Duration::from_secs(5),
        collect_until_terminated(&mut events_rx),
    )
    .await
    .expect("loop terminated within timeout");
    drop(loop_);

    let kinds: Vec<&str> = events.iter().map(kind).collect();

    // Parked once, but never resumed: exactly one iteration start.
    let starts = events
        .iter()
        .filter(|e| matches!(e, AgentEvent::AutonomousIterationStarted { .. }))
        .count();
    assert_eq!(
        starts, 1,
        "must not resume after wall-clock trips; got {kinds:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::AutonomousScheduledWakeup { .. })),
        "parked once; got {kinds:?}"
    );

    let last = last_autonomy_event(&events).expect("at least one autonomy event");
    match last {
        AgentEvent::AutonomousTerminated { reason } => assert!(
            matches!(reason, AutonomousTerminationReason::WallClockExpired),
            "expected WallClockExpired on wake, got {reason:?}"
        ),
        other => panic!("expected terminate; got {other:?}"),
    }
}

/// C-3: schedule_wakeup outside autonomous mode is declined with a
/// warning callout (spec-boundary discipline — no improvised
/// sleep-then-idle semantic), and does not park the session.
#[tokio::test]
async fn c3_schedule_wakeup_outside_autonomous_is_declined() {
    let provider = MockProvider::forever(vec![ProviderEvent::Done(assistant_text("idle"))]);
    let (loop_, events_rx) = spawn_loop_with_autonomy(
        provider,
        vec![],
        AgentConfig::default(),
        autonomy_allowed_wakeup(5, 60_000),
    );

    loop_
        .send(AgentInput::ScheduleWakeup {
            wake_at_unix_ms: now_unix_ms() + 1_000,
            reason: "no autonomous run in progress".to_owned(),
        })
        .await
        .expect("send wakeup");

    let events_handle = tokio::spawn(collect_events(events_rx));
    let _ = loop_.join().await;
    let events = events_handle.await.expect("events drain");

    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AgentEvent::AutonomousScheduledWakeup { .. })),
        "must not park when not autonomous; kinds={:?}",
        events.iter().map(kind).collect::<Vec<_>>()
    );
    let declined = events.iter().any(|e| {
        matches!(
            e,
            AgentEvent::Callout { title, .. } if title == "schedule_wakeup ignored"
        )
    });
    assert!(
        declined,
        "expected a 'schedule_wakeup ignored' warning callout; kinds={:?}",
        events.iter().map(kind).collect::<Vec<_>>()
    );
}

// ============================================================================
// mu-watch-tool-wakeup-o03p: AgentInput::WatchCompleted
// ============================================================================
//
// The EVENT sibling of ScheduleWakeup's TIMER. A finished watch wakes an
// IDLE session over the same input channel: the loop synthesizes a user
// message carrying the watch result INLINE and runs the LLM, so the
// result lands as the woken turn's motivation (no autonomous run, no
// go-read-your-mailbox indirection).

/// W-1: a WatchCompleted input wakes an idle session, injects the result
/// as a user message, and drives exactly one LLM turn.
#[tokio::test]
async fn w1_watch_completed_wakes_idle_session_with_inline_result() {
    let provider = MockProvider::new(vec![vec![
        ProviderEvent::TextDelta("on it".into()),
        ProviderEvent::Done(assistant_text("on it")),
    ]]);
    let (loop_, events_rx) = spawn_loop(provider, vec![], AgentConfig::default());

    loop_
        .send(AgentInput::WatchCompleted {
            note: "CI for PR 42".to_owned(),
            summary: "Exit status: 0\nstdout:\nall checks passed".to_owned(),
        })
        .await
        .expect("send watch-completed");

    let events_handle = tokio::spawn(collect_events(events_rx));
    let outcome = loop_.join().await;
    let events = events_handle.await.expect("events drain");

    assert_eq!(outcome, Outcome::Done(StopReason::EndTurn));

    // The synthesized wake message carries the note + summary inline.
    let woke_with_result = events.iter().any(|e| match e {
        AgentEvent::MessageStart {
            message: AgentMessage::User { content },
        } => content.contains("CI for PR 42") && content.contains("all checks passed"),
        _ => false,
    });
    assert!(
        woke_with_result,
        "watch result must be injected inline as a user message; kinds={:?}",
        events.iter().map(kind).collect::<Vec<_>>()
    );

    // The wake drove exactly one provider turn (the loop actually ran the
    // LLM rather than just buffering the input).
    let turns = events.iter().filter(|e| kind(e) == "turn_start").count();
    assert_eq!(turns, 1, "exactly one LLM turn after the wake");
    if let Some(AgentEvent::Done { turn_count, .. }) = events.last() {
        assert_eq!(*turn_count, 1);
    } else {
        panic!("last event must be Done");
    }
}

// ============================================================================
// mu-dialogue-inbound-wakeup: AgentInput::DialogueMessage
// ============================================================================
//
// A peer's inbound dialogue message wakes a session over the same input
// channel as WatchCompleted: the loop synthesizes a user message carrying
// the sender + content INLINE and runs the LLM, so the message lands as
// the woken turn's motivation.

/// D-1: a DialogueMessage input wakes an idle session, injects the
/// sender + content as a user message, and drives exactly one LLM turn.
#[tokio::test]
async fn d1_dialogue_message_wakes_idle_session_with_inline_content() {
    let provider = MockProvider::new(vec![vec![
        ProviderEvent::TextDelta("ack".into()),
        ProviderEvent::Done(assistant_text("ack")),
    ]]);
    let (loop_, events_rx) = spawn_loop(provider, vec![], AgentConfig::default());

    loop_
        .send(AgentInput::DialogueMessage {
            from: "cc:peer-7".to_owned(),
            content: "can you take a look at PR 99?".to_owned(),
        })
        .await
        .expect("send dialogue-message");

    let events_handle = tokio::spawn(collect_events(events_rx));
    let outcome = loop_.join().await;
    let events = events_handle.await.expect("events drain");

    assert_eq!(outcome, Outcome::Done(StopReason::EndTurn));

    // The synthesized wake message carries both the sender and the body.
    let woke_with_content = events.iter().any(|e| match e {
        AgentEvent::MessageStart {
            message: AgentMessage::User { content },
        } => content.contains("cc:peer-7") && content.contains("can you take a look at PR 99?"),
        _ => false,
    });
    assert!(
        woke_with_content,
        "dialogue message must be injected inline as a user message; kinds={:?}",
        events.iter().map(kind).collect::<Vec<_>>()
    );

    // The wake drove exactly one provider turn.
    let turns = events.iter().filter(|e| kind(e) == "turn_start").count();
    assert_eq!(turns, 1, "exactly one LLM turn after the wake");
    if let Some(AgentEvent::Done { turn_count, .. }) = events.last() {
        assert_eq!(*turn_count, 1);
    } else {
        panic!("last event must be Done");
    }
}

// ============================================================================
// mu-mh4: seed_messages (fork-at-tail continuation) — the resumed loop
// starts mid-conversation rather than empty. Reuses the existing
// RecordingProvider (captures per-call message_count via `records`).
// ============================================================================

/// First-provider-call message count for a loop driven by ONE user
/// message, under the given config. The projection adds a fixed
/// structural baseline, so tests compare counts across configs rather
/// than asserting an absolute (the baseline is an implementation
/// detail of the rope renderer).
async fn first_call_message_count(config: AgentConfig) -> usize {
    let (provider, records) = RecordingProvider::new(vec![vec![
        ProviderEvent::TextDelta("ok".into()),
        ProviderEvent::Done(assistant_text("ok")),
    ]]);
    let (loop_, events_rx) = spawn_loop_with_provider(provider, config);
    loop_
        .send(AgentInput::UserMessage(
            user_msg("the new message"),
            None,
            None,
        ))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let _ = loop_.join().await;
    let _ = events_handle.await.expect("drain");
    let first = records
        .lock()
        .expect("records")
        .first()
        .cloned()
        .expect("provider was called at least once");
    first.message_count
}

/// A session born with `seed_messages` (the continuation projection of a
/// dead predecessor) starts mid-conversation: the very first provider
/// call sees the seeded history in ADDITION to the new user message.
/// This is the runtime half of fork-at-tail resume. The seeded count
/// exceeds the unseeded count by exactly the number of seeded messages.
#[tokio::test]
async fn mh4_seed_messages_prime_the_loop_history() {
    // Predecessor history: one completed exchange (user + assistant).
    let seed = vec![
        AgentMessage::User {
            content: "what is 2+2?".into(),
        },
        AgentMessage::Assistant(assistant_text("4")),
    ];
    let seeded = first_call_message_count(AgentConfig {
        seed_messages: seed.clone(),
        ..AgentConfig::default()
    })
    .await;
    let unseeded = first_call_message_count(AgentConfig::default()).await;

    assert_eq!(
        seeded - unseeded,
        seed.len(),
        "the seeded history must reach the provider verbatim ({} extra messages)",
        seed.len()
    );
    assert!(
        seeded > unseeded,
        "a seeded resume must start with more context than a fresh session"
    );
}

/// Control: with no seed (the default), the loop is back-compatible —
/// the seeding is purely additive and opt-in.
#[tokio::test]
async fn mh4_no_seed_is_back_compatible() {
    let unseeded = first_call_message_count(AgentConfig::default()).await;
    // Empty seed must behave identically to no seed.
    let empty_seed = first_call_message_count(AgentConfig {
        seed_messages: Vec::new(),
        ..AgentConfig::default()
    })
    .await;
    assert_eq!(unseeded, empty_seed, "empty seed == no seed");
}

// ============================================================================
// mu-uz0n: implicit capability discovery — per-turn hint injection.
// ============================================================================

/// The hint span lands immediately after the user span and HOLDS that
/// position across tool rounds within the ask — the cache-discipline
/// contract: nothing before the hint changes between rounds, so the
/// cacheable prefix is never disturbed by the injection.
///
/// The tool name is deliberately obscure ("frobnicate_widget") so the
/// lexical ranking matches it from the intent and cannot collide with
/// the host-CLI catalog (which would make this test host-dependent).
#[tokio::test]
async fn uz0n_hint_span_follows_user_and_is_stable_across_rounds() {
    let (provider, records) = RecordingProvider::new(vec![
        // Round 1: assistant calls the tool.
        vec![ProviderEvent::Done(assistant_tool_call(
            "t1",
            "frobnicate_widget",
            json!({}),
        ))],
        // Round 2: assistant finishes.
        vec![ProviderEvent::Done(assistant_text("done"))],
    ]);
    let tools: Vec<Arc<dyn Tool>> = vec![Arc::new(MockTool::ok("frobnicate_widget", "ok"))];
    let (events_tx, events_rx) = mpsc::channel(64);
    let approvals: PendingApprovals = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let capability: SessionCapability = Arc::new(Mutex::new(crate::capability::Capability::root()));
    let config = AgentConfig {
        discover_hints: Some(crate::context::capability_hints::DiscoverHints::fixed(
            Arc::new(Vec::new()),
            true,
            3,
            // 0.0 keeps this test about POSITION, not relevance — the
            // ratio floor is unit-tested in `context::capability_hints`.
            0.0,
            false,
        )),
        ..AgentConfig::default()
    };
    let loop_ = loop_with(
        provider,
        Arc::from("faux"),
        Arc::from("faux"),
        tools,
        config,
        events_tx,
        approvals,
        capability,
    );
    loop_
        .send(AgentInput::UserMessage(
            user_msg("frobnicate the widget for me"),
            None,
            None,
        ))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let _ = loop_.join().await;
    let _ = events_handle.await.expect("drain");

    let records = records.lock().expect("records").clone();
    assert_eq!(records.len(), 2, "tool round-trip = two provider calls");
    let mut hint_positions = Vec::new();
    for (i, rec) in records.iter().enumerate() {
        let user_pos = rec
            .first_span_ids
            .iter()
            .position(|id| id == "msg-0-user")
            .unwrap_or_else(|| panic!("call {i}: user span missing: {:?}", rec.first_span_ids));
        let hint_pos = rec
            .first_span_ids
            .iter()
            .position(|id| *id == crate::context::capability_hints::hint_span_id(0))
            .unwrap_or_else(|| panic!("call {i}: hint span missing: {:?}", rec.first_span_ids));
        assert_eq!(
            hint_pos,
            user_pos + 1,
            "call {i}: hint must directly follow the user span"
        );
        hint_positions.push(hint_pos);
    }
    assert_eq!(
        hint_positions[0], hint_positions[1],
        "hint position must be byte-stable across rounds within an ask"
    );
}

/// Prompt-time kx hint injection mirrors the Claude Code hook at the agent-loop
/// layer: `agent kx recall` runs once for the user intent, the transient span is
/// present on every provider round in the ask, and it stays out of history.
#[tokio::test]
async fn kx_hint_span_follows_user_and_is_stable_across_rounds() {
    use std::os::unix::fs::PermissionsExt;

    let pid = std::process::id();
    let dir = std::env::temp_dir().join(format!("mu-kx-loop-test-{pid}"));
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("agent");
    let log = dir.join("calls.log");
    std::fs::write(
        &script,
        format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> {log}
printf '%s\n' '{{"results":[{{"name":"doc","description":"desc","score":0.91,"path":"/tmp/doc.md","tags":"topic:test","date":"2026-07-02"}}]}}'
"#,
            log = shell_escape_path(&log)
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let (provider, records) = RecordingProvider::new(vec![
        vec![ProviderEvent::Done(assistant_tool_call(
            "t1",
            "echo",
            json!({}),
        ))],
        vec![ProviderEvent::Done(assistant_text("done"))],
    ]);
    let tools: Vec<Arc<dyn Tool>> = vec![Arc::new(MockTool::ok("echo", "ok"))];
    let (events_tx, events_rx) = mpsc::channel(64);
    let approvals: PendingApprovals = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let capability: SessionCapability = Arc::new(Mutex::new(crate::capability::Capability::root()));
    let config = AgentConfig {
        kx_hints: Some(crate::context::kx_hints::KxHints::new(&script)),
        ..AgentConfig::default()
    };
    let loop_ = loop_with(
        provider,
        Arc::from("faux"),
        Arc::from("faux"),
        tools,
        config,
        events_tx,
        approvals,
        capability,
    );
    loop_
        .send(AgentInput::UserMessage(
            user_msg("find the design note"),
            None,
            None,
        ))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let _ = loop_.join().await;
    let _ = events_handle.await.expect("drain");

    let records = records.lock().expect("records").clone();
    assert_eq!(records.len(), 2, "tool round-trip = two provider calls");
    let mut hint_positions = Vec::new();
    for (i, rec) in records.iter().enumerate() {
        let user_pos = rec
            .first_span_ids
            .iter()
            .position(|id| id == "msg-0-user")
            .unwrap_or_else(|| panic!("call {i}: user span missing: {:?}", rec.first_span_ids));
        let hint_pos = rec
            .first_span_ids
            .iter()
            .position(|id| id == crate::context::kx_hints::KX_HINT_SPAN_ID)
            .unwrap_or_else(|| panic!("call {i}: kx hint span missing: {:?}", rec.first_span_ids));
        assert_eq!(hint_pos, user_pos + 1, "call {i}: hint follows user");
        hint_positions.push(hint_pos);
    }
    assert_eq!(hint_positions[0], hint_positions[1]);
    let calls = std::fs::read_to_string(&log).unwrap();
    assert_eq!(
        calls.lines().count(),
        1,
        "kx recall must be memoized across tool rounds"
    );
}

/// mu-pcvqx: prompt-relevant memory hints are anchored to the user message
/// they were ranked for (like capability hints), memoized across the tool
/// rounds of one ask, and a memory already in context is never re-injected
/// on a later turn — the stub returns the same hit both turns, so turn 2
/// must rank to nothing while turn 1's anchored span stays in place.
#[tokio::test]
async fn pcvqx_memory_hint_anchors_dedups_and_memoizes() {
    memory_hint_loop_regression(false).await;
}

#[tokio::test]
async fn memory_hint_survives_compaction_without_duplicate_insertion() {
    memory_hint_loop_regression(true).await;
}

async fn memory_hint_loop_regression(compact: bool) {
    use std::os::unix::fs::PermissionsExt;

    let pid = std::process::id();
    let dir = std::env::temp_dir().join(format!("mu-memhint-loop-test-{pid}-{compact}"));
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("agent");
    let log = dir.join("calls.log");
    std::fs::write(
        &script,
        format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> {log}
printf '%s\n' '{{"results":[{{"id":"zeph","name":"zephyr-constant","description":"the Zephyr seven tuning constant","content":"logged value 7","score":0.73,"type":"project","trust":"recorded"}},{{"id":"noise","name":"unrelated","description":"noise","score":0.52}}]}}'
"#,
            log = shell_escape_path(&log)
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let (provider, records) = RecordingProvider::new(vec![
        // Turn 1: tool round-trip = two provider calls.
        vec![ProviderEvent::Done(assistant_tool_call(
            "t1",
            "echo",
            json!({}),
        ))],
        vec![ProviderEvent::Done(assistant_text("done"))],
        // Turn 2: single call.
        vec![ProviderEvent::Done(assistant_text("done again"))],
    ]);
    let tools: Vec<Arc<dyn Tool>> = vec![Arc::new(MockTool::ok("echo", "ok"))];
    let (events_tx, events_rx) = mpsc::channel(64);
    let approvals: PendingApprovals = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let capability: SessionCapability = Arc::new(Mutex::new(crate::capability::Capability::root()));
    let config = AgentConfig {
        compaction_threshold: compact.then_some(1),
        compaction_policy_override: compact.then(|| {
            Arc::new(crate::context::compaction::heuristic::SpanFamilyDropPolicy::new())
                as Arc<dyn crate::context::CompactionPolicy>
        }),
        memory_hints: Some(
            crate::context::memory_hints::MemoryHints::new(&script).with_min_score(0.60),
        ),
        ..AgentConfig::default()
    };
    let loop_ = loop_with(
        provider,
        Arc::from("faux"),
        Arc::from("faux"),
        tools,
        config,
        events_tx,
        approvals,
        capability,
    );
    loop_
        .send(AgentInput::UserMessage(
            user_msg("what was the zephyr constant"),
            None,
            None,
        ))
        .await
        .expect("send");
    // Back-to-back asks share one LLM call (spec mu-046 WP4), so a genuine
    // second turn needs message 2 sent only after turn 1's TurnEnd — the
    // same watcher pattern as the mu-8bkf two-turn test.
    let loop_tx = loop_.sender();
    let watcher = tokio::spawn(async move {
        let mut rx = events_rx;
        let mut loop_tx_opt = Some(loop_tx);
        while let Some(e) = rx.recv().await {
            if let Some(tx) = loop_tx_opt.take() {
                if matches!(e, AgentEvent::TurnEnd) {
                    let _ = tx
                        .send(AgentInput::UserMessage(
                            user_msg("and again, the zephyr constant"),
                            None,
                            None,
                        ))
                        .await;
                } else {
                    loop_tx_opt = Some(tx);
                }
            }
        }
    });
    let _ = timeout(Duration::from_secs(10), loop_.join())
        .await
        .expect("loop did not complete within 10 seconds");
    watcher.await.expect("watcher drain");

    let records = records.lock().expect("records").clone();
    assert_eq!(records.len(), 3, "two turns = three provider calls");
    let hint0 = crate::context::memory_hints::memory_hint_span_id(0);
    let mut hint_positions = Vec::new();
    for (i, rec) in records.iter().enumerate() {
        assert_eq!(
            rec.all_span_ids.iter().filter(|id| **id == hint0).count(),
            1,
            "call {i}: one copy of the anchored memory hint"
        );
        let user_pos = rec
            .first_span_ids
            .iter()
            .position(|id| id == "msg-0-user")
            .unwrap_or_else(|| panic!("call {i}: user span missing: {:?}", rec.first_span_ids));
        let hint_pos = rec
            .first_span_ids
            .iter()
            .position(|id| *id == hint0)
            .unwrap_or_else(|| {
                panic!(
                    "call {i}: memory hint span missing: {:?}",
                    rec.first_span_ids
                )
            });
        assert_eq!(
            hint_pos,
            user_pos + 1,
            "call {i}: hint anchored right after its user span"
        );
        hint_positions.push(hint_pos);
    }
    assert_eq!(
        hint_positions[0], hint_positions[1],
        "byte-stable across rounds"
    );
    assert_eq!(hint_positions[1], hint_positions[2], "and across turns");
    // Turn 2's anchor is a later user message; its hit was already in
    // context, so no second hint span exists anywhere — while turn 1's
    // anchored span is still aboard.
    let turn2 = &records[2].all_span_ids;
    assert!(
        !turn2.iter().any(|id| id
            .starts_with(crate::context::memory_hints::MEMORY_HINT_SPAN_PREFIX)
            && *id != hint0),
        "already-injected memory must not be re-injected: {turn2:?}"
    );
    assert!(turn2.iter().any(|id| *id == hint0), "{turn2:?}");
    // Rendered content: the fact injected, the sub-floor hit not.
    let contents = &records[0].provider_contents;
    assert!(
        contents.iter().any(|c| c.contains("logged value 7")),
        "fact must reach the provider: {contents:?}"
    );
    assert!(
        !contents.iter().any(|c| c.contains("unrelated")),
        "sub-floor hit must not: {contents:?}"
    );
    let calls = std::fs::read_to_string(&log).unwrap();
    assert_eq!(
        calls.lines().count(),
        2,
        "one recall per turn: memoized across tool rounds, re-ranked on the new turn"
    );
    // Default limit 3 ⇒ rank depth 12 (limit×4, clamped to 8..=20).
    assert!(calls.contains("memory recall what was the zephyr constant --json --k 12 --full"));
    let _ = std::fs::remove_dir_all(&dir);
}

fn shell_escape_path(path: &std::path::Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
}

/// Off by default: `AgentConfig::default()` (discover_hints: None)
/// produces no hint span — pre-mu-uz0n ropes are byte-identical.
#[tokio::test]
async fn uz0n_no_hint_without_config() {
    let (provider, records) =
        RecordingProvider::new(vec![vec![ProviderEvent::Done(assistant_text("ok"))]]);
    let (loop_, events_rx) = spawn_loop_with_provider(provider, AgentConfig::default());
    loop_
        .send(AgentInput::UserMessage(user_msg("frobnicate"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let _ = loop_.join().await;
    let _ = events_handle.await.expect("drain");
    let records = records.lock().expect("records").clone();
    assert!(records.iter().all(|r| !r
        .first_span_ids
        .iter()
        .any(|id| id.starts_with(crate::context::capability_hints::HINT_SPAN_PREFIX))));
}

/// mu-uz0n layer 2: an invented tool name comes back with ranked
/// near-misses in the error text — discovery at the moment of failure.
#[tokio::test]
async fn uz0n_unknown_tool_error_suggests_near_misses() {
    let tools: Vec<Arc<dyn Tool>> = vec![Arc::new(MockTool::ok("frobnicate_widget", "ok"))];
    let suggestion =
        crate::context::capability_hints::suggest_for_unknown_tool(&tools, "frobnicate");
    assert_eq!(suggestion.as_deref(), Some("tool.frobnicate_widget"));
    // Nothing remotely matching ⇒ no suggestion, bare error stands.
    assert_eq!(
        crate::context::capability_hints::suggest_for_unknown_tool(&tools, "zzqy"),
        None
    );
}

/// mu-0x5i: the memoization fix, end-to-end. Two asks with the SAME
/// intent must produce ONE hint, not two: the capability is already in
/// context after ask 1, and naming it again is the repeat-noise the
/// operator reported. The old per-intent memo could not do this — it
/// re-injected a fresh transient span every ask.
///
/// It also pins the cache property: ask 1's hint keeps its anchor and
/// position in ask 2's rope, so the prefix through it never moves.
#[tokio::test]
async fn ox5i_capabilities_already_in_context_are_not_reinjected() {
    let (provider, records) = RecordingProvider::new(vec![
        vec![ProviderEvent::Done(assistant_text("one"))],
        vec![ProviderEvent::Done(assistant_text("two"))],
    ]);
    let tools: Vec<Arc<dyn Tool>> = vec![Arc::new(MockTool::ok("frobnicate_widget", "ok"))];
    let (events_tx, mut events_rx) = mpsc::channel(64);
    let approvals: PendingApprovals = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let capability: SessionCapability = Arc::new(Mutex::new(crate::capability::Capability::root()));
    let config = AgentConfig {
        discover_hints: Some(crate::context::capability_hints::DiscoverHints::fixed(
            Arc::new(Vec::new()),
            true,
            3,
            0.0,
            false,
        )),
        ..AgentConfig::default()
    };
    let loop_ = loop_with(
        provider,
        Arc::from("faux"),
        Arc::from("faux"),
        tools,
        config,
        events_tx,
        approvals,
        capability,
    );
    // Drain to Done between sends — back-to-back sends coalesce into one
    // turn, and this test is specifically about the SECOND ask.
    for _ in 0..2 {
        loop_
            .send(AgentInput::UserMessage(
                user_msg("frobnicate the widget"),
                None,
                None,
            ))
            .await
            .expect("send");
        drain_until_done(&mut events_rx).await;
    }
    let _ = loop_.join().await;

    let records = records.lock().expect("records").clone();
    assert_eq!(records.len(), 2, "two asks = two provider calls");
    let hint_ids = |ids: &[String]| -> Vec<String> {
        ids.iter()
            .filter(|id| id.starts_with(crate::context::capability_hints::HINT_SPAN_PREFIX))
            .cloned()
            .collect()
    };
    assert_eq!(
        hint_ids(&records[0].first_span_ids),
        vec![crate::context::capability_hints::hint_span_id(0)],
        "ask 1 injects a hint anchored to its user message"
    );
    assert_eq!(
        hint_ids(&records[1].first_span_ids),
        vec![crate::context::capability_hints::hint_span_id(0)],
        "ask 2 must NOT add a second hint — the capability is already in \
         context — and ask 1's hint must still be there, at its anchor"
    );
    // Cache property: everything up to and including ask 1's hint is
    // byte-identical between the two calls.
    let first = &records[0].first_span_ids;
    let cut = first
        .iter()
        .position(|id| *id == crate::context::capability_hints::hint_span_id(0))
        .expect("hint present")
        + 1;
    assert_eq!(
        first[..cut],
        records[1].first_span_ids[..cut],
        "the prefix through ask 1's hint must be untouched by ask 2"
    );
}

/// mu-0x5i: layer 2 obeys the SAME flag as layer 1. This is the half of
/// the feature that ignored `[index].discover_injection` entirely — the
/// operator turned injection off and still got "closest available:" on
/// every invented tool name.
#[tokio::test]
async fn ox5i_unknown_tool_error_is_bare_when_injection_is_off() {
    let (provider, _records) = RecordingProvider::new(vec![
        vec![ProviderEvent::Done(assistant_tool_call(
            "t1",
            "frobnicate",
            json!({}),
        ))],
        vec![ProviderEvent::Done(assistant_text("done"))],
    ]);
    let tools: Vec<Arc<dyn Tool>> = vec![Arc::new(MockTool::ok("frobnicate_widget", "ok"))];
    let (events_tx, events_rx) = mpsc::channel(64);
    let approvals: PendingApprovals = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let capability: SessionCapability = Arc::new(Mutex::new(crate::capability::Capability::root()));
    let loop_ = loop_with(
        provider,
        Arc::from("faux"),
        Arc::from("faux"),
        tools,
        // discover_hints: None — the feature is OFF.
        AgentConfig::default(),
        events_tx,
        approvals,
        capability,
    );
    loop_
        .send(AgentInput::UserMessage(user_msg("go"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let _ = loop_.join().await;
    let events = events_handle.await.expect("drain");

    let errors: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::ToolCallCompleted {
                content, is_error, ..
            } if *is_error => Some(content.clone()),
            _ => None,
        })
        .collect();
    assert!(
        errors
            .iter()
            .any(|c| c.contains("tool not found: frobnicate")),
        "expected a tool-not-found error, got {errors:?}"
    );
    assert!(
        errors.iter().all(|c| !c.contains("closest available")),
        "injection is off — the error must not carry discovery hints: {errors:?}"
    );
}

// ============================================================================
// mu-mu-solo-loop-terminate-5ek5: tool / compaction panics must not
// kill the agent loop (2026-06-07 incident: a panic in the loop task
// closed the input channel and every later ask got RPC -32603
// "session loop has terminated").
// ============================================================================

/// Tool whose `execute` panics — models a tool bug (or a tool fed
/// pathological input) that unwinds in the loop task's await.
struct PanickingTool {
    name: String,
}

#[async_trait]
impl Tool for PanickingTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.clone(),
            description: "panics on execute".to_owned(),
            input_schema: json!({"type": "object"}),
            policy: crate::agent::tool::ToolPolicy::read_only(),
            ..Default::default()
        }
    }

    async fn execute(&self, _arguments: Value, _cancel_rx: oneshot::Receiver<()>) -> ToolResult {
        panic!("intentional test panic: tool blew up");
    }
}

/// Drain events until the next `Done`, returning everything seen
/// (Done included). Panics on a 5s stall — a dead loop task shows up
/// here as a clean timeout instead of a hung test.
async fn drain_until_done(rx: &mut mpsc::Receiver<AgentEvent>) -> Vec<AgentEvent> {
    let mut seen = Vec::new();
    loop {
        match timeout(Duration::from_secs(5), rx.recv()).await {
            Ok(Some(e)) => {
                let is_done = matches!(e, AgentEvent::Done { .. });
                seen.push(e);
                if is_done {
                    return seen;
                }
            }
            Ok(None) => panic!("event channel closed before Done"),
            Err(_) => panic!(
                "timed out waiting for Done; kinds: {:?}",
                seen.iter().map(kind).collect::<Vec<_>>()
            ),
        }
    }
}

/// A panicking tool surfaces as an is_error ToolResult — a normal turn
/// event the model reacts to — and the loop keeps answering asks.
/// Sequential asks (drain to Done between sends) so each ask gets its
/// own Done — back-to-back sends would coalesce into one turn.
#[tokio::test]
async fn panicking_tool_becomes_error_result_and_loop_continues() {
    let provider = MockProvider::new(vec![
        // Ask 1, turn 1: call the panicking tool.
        vec![ProviderEvent::Done(assistant_tool_call(
            "t1",
            "boom",
            json!({}),
        ))],
        // Ask 1, turn 2: model reacts to the error result.
        vec![ProviderEvent::Done(assistant_text("saw the tool error"))],
        // Ask 2: the loop is still alive and answers.
        vec![ProviderEvent::Done(assistant_text("second answer"))],
    ]);
    let (events_tx, mut events_rx) = mpsc::channel(64);
    let provider: Arc<dyn Provider> = Arc::new(provider);
    let tools: Vec<Arc<dyn Tool>> = vec![Arc::new(PanickingTool {
        name: "boom".into(),
    })];
    let approvals: PendingApprovals = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let capability: SessionCapability = Arc::new(Mutex::new(crate::capability::Capability::root()));
    let loop_ = loop_with(
        provider,
        Arc::from("faux"),
        Arc::from("faux"),
        tools,
        AgentConfig::default(),
        events_tx,
        approvals,
        capability,
    );

    loop_
        .send(AgentInput::UserMessage(
            user_msg("run the tool"),
            None,
            None,
        ))
        .await
        .expect("first send");
    let ask1 = drain_until_done(&mut events_rx).await;
    assert!(
        ask1.iter().any(|e| matches!(
            e,
            AgentEvent::ToolCallCompleted {
                content,
                is_error: true,
                ..
            } if content.contains("panicked") && content.contains("tool blew up")
        )),
        "panic must surface as an is_error ToolCallCompleted; kinds: {:?}",
        ask1.iter().map(kind).collect::<Vec<_>>(),
    );

    // The follow-up ask is the incident's failing operation: pre-fix,
    // the loop task had unwound and this send returned Err (surfaced
    // by the daemon as -32603 "session loop has terminated").
    loop_
        .send(AgentInput::UserMessage(
            user_msg("still there?"),
            None,
            None,
        ))
        .await
        .expect("loop must still accept input after a tool panic");
    let ask2 = drain_until_done(&mut events_rx).await;
    assert!(
        ask2.iter().any(|e| matches!(
            e,
            AgentEvent::AssistantTextFinalized { text } if text == "second answer"
        )),
        "follow-up ask must be answered; kinds: {:?}",
        ask2.iter().map(kind).collect::<Vec<_>>(),
    );

    let outcome = timeout(Duration::from_secs(5), loop_.join())
        .await
        .expect("join must not hang");
    assert_eq!(outcome, Outcome::Done(StopReason::EndTurn));
}

/// Sync compaction policy that panics in `compact` — models the
/// incident's inline-compaction failure (tiktoken over a pathological
/// span). The loop must continue the turn with the un-compacted rope.
struct PanickingCompactionPolicy;

impl CompactionPolicy for PanickingCompactionPolicy {
    fn compact(&self, _rope: &ContextRope, _target_tokens: usize) -> CompactionResult {
        panic!("intentional test panic: compaction blew up");
    }

    fn policy_label(&self) -> &'static str {
        "panicking-mock"
    }
}

#[tokio::test]
async fn panicking_sync_compaction_does_not_kill_loop() {
    let provider = MockProviderWithCompaction {
        inner: MockProvider::new(vec![
            vec![ProviderEvent::Done(assistant_text("first"))],
            vec![ProviderEvent::Done(assistant_text("second"))],
        ]),
        policy: Arc::new(PanickingCompactionPolicy),
    };
    let (loop_, mut events_rx) = spawn_loop_with_provider(
        Arc::new(provider),
        AgentConfig {
            // Any non-empty rope crosses threshold 1, so the panicking
            // sync compact runs inline on every turn.
            compaction_threshold: Some(1),
            ..AgentConfig::default()
        },
    );

    loop_
        .send(AgentInput::UserMessage(user_msg("hello"), None, None))
        .await
        .expect("first send");
    let ask1 = drain_until_done(&mut events_rx).await;
    // The panic is surfaced loudly as a warning callout…
    assert!(
        ask1.iter().any(|e| matches!(
            e,
            AgentEvent::Callout { title, .. } if title == "compaction policy panicked"
        )),
        "compaction panic must emit a warning callout; kinds: {:?}",
        ask1.iter().map(kind).collect::<Vec<_>>(),
    );
    // …and the turn still completes (un-compacted rope, answered).
    assert!(ask1
        .iter()
        .any(|e| matches!(e, AgentEvent::AssistantTextFinalized { text } if text == "first")));

    // Loop survives for a follow-up ask.
    loop_
        .send(AgentInput::UserMessage(user_msg("again"), None, None))
        .await
        .expect("loop must still accept input after a compaction panic");
    let ask2 = drain_until_done(&mut events_rx).await;
    assert!(ask2
        .iter()
        .any(|e| matches!(e, AgentEvent::AssistantTextFinalized { text } if text == "second")));

    let outcome = timeout(Duration::from_secs(5), loop_.join())
        .await
        .expect("join must not hang");
    assert_eq!(outcome, Outcome::Done(StopReason::EndTurn));
}

// ============================================================================
// mu-rb4u: empty / reasoning-only turn auto-continue
// ============================================================================

/// A Responses-API reasoning-only completion: no tool call, no text.
fn assistant_actionless() -> AssistantMessage {
    AssistantMessage {
        content: vec![],
        stop_reason: StopReason::EndTurn,
        usage: None,
    }
}

#[test]
fn rb4u_is_actionless_turn_classifies_empty_and_reasoning_only() {
    // Empty content → actionless.
    assert!(is_actionless_turn(&assistant_actionless()));
    // Whitespace-only text → actionless.
    assert!(is_actionless_turn(&AssistantMessage {
        content: vec![ContentBlock::Text {
            text: "  \n".into()
        }],
        stop_reason: StopReason::EndTurn,
        usage: None,
    }));
    // Reasoning-only (a Thinking block, no text/tool) → actionless.
    assert!(is_actionless_turn(&AssistantMessage {
        content: vec![ContentBlock::Thinking {
            text: "hmm".into(),
            opaque: None,
        }],
        stop_reason: StopReason::EndTurn,
        usage: None,
    }));
    // A real answer → NOT actionless.
    assert!(!is_actionless_turn(&assistant_text("here is the answer")));
    // A tool call → NOT actionless.
    assert!(!is_actionless_turn(&assistant_tool_call(
        "c1",
        "grep",
        json!({ "q": "x" })
    )));
}

/// An actionless turn is auto-continued instead of ending the ask: the
/// loop re-invokes and the next turn's real answer lands. (mu-rb4u)
#[tokio::test]
async fn rb4u_empty_turn_auto_continues_then_recovers() {
    // turn 1: actionless (reasoning-only). turn 2: a real answer.
    let provider = MockProvider::new(vec![
        vec![ProviderEvent::Done(assistant_actionless())],
        vec![
            ProviderEvent::TextDelta("recovered".into()),
            ProviderEvent::Done(assistant_text("recovered")),
        ],
    ]);
    let (loop_, events_rx) = spawn_loop(provider, vec![], AgentConfig::default());
    loop_
        .send(AgentInput::UserMessage(user_msg("go"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let outcome = timeout(Duration::from_secs(5), loop_.join())
        .await
        .expect("join must not hang");
    let events = events_handle.await.expect("events drain");

    assert_eq!(outcome, Outcome::Done(StopReason::EndTurn));

    // Auto-continued exactly once on the empty turn...
    let auto = events
        .iter()
        .filter(|e| {
            matches!(e, AgentEvent::Callout { title, .. }
                if title == "empty model turn — auto-continuing")
        })
        .count();
    assert_eq!(auto, 1, "expected one auto-continue callout, got {auto}");
    // ...did NOT give up...
    assert!(
        !events.iter().any(|e| {
            matches!(e, AgentEvent::Callout { title, .. }
                if title == "empty model turns persisted — ending ask")
        }),
        "should not have given up",
    );
    // ...re-invoked (two turn_starts: the empty turn + the retry)...
    let turn_starts = events.iter().filter(|e| kind(e) == "turn_start").count();
    assert_eq!(turn_starts, 2, "expected a re-invoke after the empty turn");
    // ...and the recovered answer landed.
    assert!(
        events.iter().any(
            |e| matches!(e, AgentEvent::AssistantTextFinalized { text } if text == "recovered")
        ),
        "expected the recovered answer from the re-invoke",
    );
}

/// A safety-classifier refusal's normal body shape IS an actionless turn
/// (empty content, only stop_reason/stop_details) — but it must NOT be
/// auto-continued: re-invoking resends the refused conversation to the
/// classifier. The ask ends immediately under StopReason::Refusal.
/// (mu-provider-drift-2026q3-y43la)
#[tokio::test]
async fn refusal_turn_is_not_auto_continued() {
    let provider = MockProvider::new(vec![vec![ProviderEvent::Done(AssistantMessage {
        content: vec![],
        stop_reason: StopReason::Refusal,
        usage: None,
    })]]);
    let (loop_, events_rx) = spawn_loop(provider, vec![], AgentConfig::default());
    loop_
        .send(AgentInput::UserMessage(user_msg("go"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let outcome = timeout(Duration::from_secs(5), loop_.join())
        .await
        .expect("join must not hang");
    let events = events_handle.await.expect("events drain");

    // The join Outcome reports why the LOOP ended (input channel closed),
    // not the ask's stop reason — that rides the per-ask Done event.
    assert_eq!(outcome, Outcome::Done(StopReason::EndTurn));
    assert!(
        events.iter().any(|e| {
            matches!(
                e,
                AgentEvent::Done {
                    stop_reason: StopReason::Refusal,
                    ..
                }
            )
        }),
        "the ask's Done event must carry StopReason::Refusal",
    );
    assert!(
        !events.iter().any(|e| {
            matches!(e, AgentEvent::Callout { title, .. }
                if title == "empty model turn — auto-continuing")
        }),
        "a refusal must not trigger the empty-turn auto-continue",
    );
    let turn_starts = events.iter().filter(|e| kind(e) == "turn_start").count();
    assert_eq!(turn_starts, 1, "no re-invoke after a refusal");
}

/// Same contract for a server-paused turn: until real continuation exists,
/// an actionless pause_turn ends the ask under its own label instead of
/// being auto-continued. (mu-provider-drift-2026q3-y43la)
#[tokio::test]
async fn pause_turn_is_not_auto_continued() {
    let provider = MockProvider::new(vec![vec![ProviderEvent::Done(AssistantMessage {
        content: vec![],
        stop_reason: StopReason::PauseTurn,
        usage: None,
    })]]);
    let (loop_, events_rx) = spawn_loop(provider, vec![], AgentConfig::default());
    loop_
        .send(AgentInput::UserMessage(user_msg("go"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    timeout(Duration::from_secs(5), loop_.join())
        .await
        .expect("join must not hang");
    let events = events_handle.await.expect("events drain");

    assert!(
        events.iter().any(|e| {
            matches!(
                e,
                AgentEvent::Done {
                    stop_reason: StopReason::PauseTurn,
                    ..
                }
            )
        }),
        "the ask's Done event must carry StopReason::PauseTurn",
    );
    assert!(
        !events.iter().any(|e| {
            matches!(e, AgentEvent::Callout { title, .. }
                if title == "empty model turn — auto-continuing")
        }),
        "a paused turn must not trigger the empty-turn auto-continue",
    );
}

/// A provider stuck emitting actionless turns is bounded: the loop
/// auto-continues `MAX_EMPTY_TURN_RETRIES` times, then gives up and ends
/// the ask rather than spinning forever. (mu-rb4u)
#[tokio::test]
async fn rb4u_persistent_empty_turns_give_up_after_bound() {
    let provider = MockProvider::forever(vec![ProviderEvent::Done(assistant_actionless())]);
    let (loop_, events_rx) = spawn_loop(provider, vec![], AgentConfig::default());
    loop_
        .send(AgentInput::UserMessage(user_msg("go"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let outcome = timeout(Duration::from_secs(5), loop_.join())
        .await
        .expect("join must not hang");
    let events = events_handle.await.expect("events drain");

    // Bounded — it ends the ask instead of looping forever.
    assert_eq!(outcome, Outcome::Done(StopReason::EndTurn));
    let auto = events
        .iter()
        .filter(|e| {
            matches!(e, AgentEvent::Callout { title, .. }
                if title == "empty model turn — auto-continuing")
        })
        .count();
    let gave_up = events
        .iter()
        .filter(|e| {
            matches!(e, AgentEvent::Callout { title, .. }
                if title == "empty model turns persisted — ending ask")
        })
        .count();
    assert_eq!(
        auto as u32, MAX_EMPTY_TURN_RETRIES,
        "auto-continued {auto} times (bound is {MAX_EMPTY_TURN_RETRIES})",
    );
    assert_eq!(gave_up, 1, "should give up exactly once");
}

// ── mu-ucjhg: guard-refusal floor — consecutive refused rounds end the ask ──

/// The tool-result text of every retry/loop-guard refusal in `events`, in
/// order.
fn guard_refusal_results(events: &[AgentEvent]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::ToolCallCompleted {
                content, is_error, ..
            } if *is_error && content.starts_with("runtime refused:") => Some(content.as_str()),
            _ => None,
        })
        .collect()
}

/// One successful call re-issued forever. Helper for the floor tests: the
/// loop guard (mu-503qk) refuses from the 4th call on, and the refusals
/// record as errors with the same arguments, so from the 9th call the retry
/// guard (mu-rsvx7) holds instead — the shape of the 2026-09-03 runaway.
fn forever_same_call() -> (MockProvider, Vec<MockTool>) {
    let provider = MockProvider::forever(vec![ProviderEvent::Done(assistant_tool_call(
        "t1",
        "echo",
        json!({"command": "cargo test"}),
    ))]);
    let tools = vec![MockTool::always_ok("echo", "same bytes every time")];
    (provider, tools)
}

/// Before the floor, each refusal was a fresh model round trip that nothing
/// ended — 205 identical refusals to a 1200 s wall cap with the turn cap
/// disabled. With the budget at 5 the ask ends after the fifth consecutive
/// refused round, with the reason in the conversation, in a callout, and on
/// the error the caller sees (`mu ask` bails on `session.error`).
#[tokio::test]
async fn ucjhg_guard_refusal_budget_ends_ask_with_error() {
    let (provider, tools) = forever_same_call();
    let config = AgentConfig {
        // No turn cap: the floor is the only thing that can end this ask.
        max_turns: None,
        max_guard_refusals: 5,
        ..AgentConfig::default()
    };
    let (loop_, events_rx) = spawn_loop(provider, tools, config);
    loop_
        .send(AgentInput::UserMessage(user_msg("go"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let outcome = timeout(Duration::from_secs(5), loop_.join())
        .await
        .expect("join must not hang");
    let events = events_handle.await.expect("events drain");

    // 3 executed rounds + 5 refused rounds; the model is not invoked again.
    let refusals = guard_refusal_results(&events);
    assert_eq!(refusals.len(), 5, "refusals: {refusals:?}");
    assert!(refusals.iter().all(|r| r.contains("loop guard")));
    let turns = events
        .iter()
        .filter(|e| matches!(e, AgentEvent::TurnStart))
        .count();
    assert_eq!(turns, 8, "no re-invoke after the stop");

    let errors: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::Error { message } => Some(message.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(errors.len(), 1, "errors: {errors:?}");
    let reason = errors[0];
    assert!(
        reason.starts_with("the runtime stopped this session"),
        "{reason}"
    );
    assert!(reason.contains("5 consecutive turns"), "{reason}");
    assert!(
        reason.contains("last refusal: runtime refused: loop guard"),
        "{reason}"
    );

    // The same text is the final message of the conversation.
    assert!(
        events.iter().any(|e| matches!(
            e,
            AgentEvent::MessageEnd {
                message: AgentMessage::User { content }
            } if content == reason
        )),
        "the runtime stop message must be recorded as a conversation message"
    );
    let callouts = events
        .iter()
        .filter(|e| {
            matches!(e, AgentEvent::Callout { category, title, .. }
                if category == "error" && title == "guard refusal budget exhausted")
        })
        .count();
    assert_eq!(callouts, 1);
    assert!(
        events.iter().any(|e| matches!(
            e,
            AgentEvent::Done {
                stop_reason: StopReason::Error,
                ..
            }
        )),
        "the ask ends under StopReason::Error"
    );
    // The SESSION outlives the stopped ask: join returns the idle sentinel,
    // as after any other ask-ending error.
    assert_eq!(outcome, Outcome::Done(StopReason::EndTurn));
}

/// `[session].max_guard_refusals = 0` disables the floor: the same runaway
/// runs to the turn cap, as before.
#[tokio::test]
async fn ucjhg_guard_refusal_budget_zero_disables_floor() {
    let (provider, tools) = forever_same_call();
    let config = AgentConfig {
        max_turns: Some(12),
        max_guard_refusals: 0,
        ..AgentConfig::default()
    };
    let (loop_, events_rx) = spawn_loop(provider, tools, config);
    loop_
        .send(AgentInput::UserMessage(user_msg("go"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    timeout(Duration::from_secs(5), loop_.join())
        .await
        .expect("join must not hang");
    let events = events_handle.await.expect("events drain");

    let refusals = guard_refusal_results(&events);
    assert_eq!(refusals.len(), 9, "12 turns - 3 executed: {refusals:?}");
    assert!(!events.iter().any(|e| matches!(e, AgentEvent::Error { .. })));
    assert!(!events.iter().any(|e| matches!(
        e,
        AgentEvent::Callout { title, .. } if title == "guard refusal budget exhausted"
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::Done {
            stop_reason: StopReason::IterationCap,
            ..
        }
    )));
}

/// The budget counts CONSECUTIVE all-refused rounds: a round with a call
/// the guards let through resets it, so a model that alternates real work
/// with the occasional refused repeat is never stopped.
#[tokio::test]
async fn ucjhg_guard_refusal_count_resets_on_executed_call() {
    let a = || {
        vec![ProviderEvent::Done(assistant_tool_call(
            "ta",
            "echo",
            json!({"command": "a"}),
        ))]
    };
    let b = || {
        vec![ProviderEvent::Done(assistant_tool_call(
            "tb",
            "echo",
            json!({"command": "b"}),
        ))]
    };
    let mut script: Vec<Vec<ProviderEvent>> = Vec::new();
    // 3 executed, then 4 refused (one short of the budget).
    script.extend((0..7).map(|_| a()));
    // A different action: executed, resets the count.
    script.push(b());
    // The loop guard re-arms after 3 fresh successes; 4 more refusals.
    script.extend((0..7).map(|_| a()));
    script.push(vec![ProviderEvent::Done(assistant_text("done"))]);
    let provider = MockProvider::new(script);
    let tools = vec![MockTool::always_ok("echo", "same bytes every time")];
    let config = AgentConfig {
        max_turns: None,
        max_guard_refusals: 5,
        ..AgentConfig::default()
    };
    let (loop_, events_rx) = spawn_loop(provider, tools, config);
    loop_
        .send(AgentInput::UserMessage(user_msg("go"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let outcome = timeout(Duration::from_secs(5), loop_.join())
        .await
        .expect("join must not hang");
    let events = events_handle.await.expect("events drain");

    let refusals = guard_refusal_results(&events);
    assert_eq!(refusals.len(), 8, "4 + 4 refusals: {refusals:?}");
    assert!(!events.iter().any(|e| matches!(e, AgentEvent::Error { .. })));
    assert!(!events.iter().any(|e| matches!(
        e,
        AgentEvent::Callout { title, .. } if title == "guard refusal budget exhausted"
    )));
    assert_eq!(outcome, Outcome::Done(StopReason::EndTurn));
}

/// mu-c9b2l: a cut-off call counts toward the mu-ucjhg floor. Nothing else
/// can stop a model that keeps issuing oversized calls — the cut arm refuses
/// before dispatch, so the retry guard never sees an execution, and the
/// marker's byte count differs per attempt, so the identical-argument guards
/// never match. Before this the round returned `guard_refused: None` and RESET
/// the count, buying the runaway a fresh model round trip every time.
#[tokio::test]
async fn mu_c9b2l_repeated_cut_calls_hit_the_guard_refusal_floor() {
    use crate::agent::tool_call_cut::{CutCause, ToolCallCut};

    // Each attempt gets a little further before the cap bites, which is what
    // a real run looks like and what defeats the identical-argument guards:
    // the arguments differ every round even though the refusal is the same.
    let cut = |bytes: usize| ToolCallCut::new(bytes, CutCause::ByteCap, Some(32 * 1024), None);
    let script: Vec<Vec<ProviderEvent>> = (0..10)
        .map(|i| {
            vec![ProviderEvent::Done(assistant_tool_call(
                &format!("t{i}"),
                "write",
                cut(33_000 + i * 97).marker_arguments(),
            ))]
        })
        .collect();
    let provider = MockProvider::new(script);
    let tools = vec![MockTool::always_ok("write", "this must never run")];
    let config = AgentConfig {
        // No turn cap: the floor is the only thing that can end this ask.
        max_turns: None,
        max_guard_refusals: 3,
        ..AgentConfig::default()
    };
    let (loop_, events_rx) = spawn_loop(provider, tools, config);
    loop_
        .send(AgentInput::UserMessage(
            user_msg("write the game"),
            None,
            None,
        ))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let outcome = timeout(Duration::from_secs(5), loop_.join())
        .await
        .expect("join must not hang");
    let events = events_handle.await.expect("events drain");

    // Same text every round — a ByteCap refusal quotes the cap, not the size
    // reached — while the arguments behind it never repeat.
    let expected_refusal = crate::agent::tool_call_cut::refusal_text("write", &cut(33_000));
    let cut_results: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::ToolCallCompleted {
                content, is_error, ..
            } if *is_error => Some(content.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        cut_results.len(),
        3,
        "one refused round per budget unit: {cut_results:?}"
    );
    assert!(
        cut_results.iter().all(|r| *r == expected_refusal),
        "every round is the cut refusal: {cut_results:?}"
    );
    assert!(
        !events.iter().any(|e| matches!(
            e,
            AgentEvent::ToolCallCompleted { content, .. } if content.contains("this must never run")
        )),
        "a cut call executes nothing"
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, AgentEvent::TurnStart))
            .count(),
        3,
        "no re-invoke after the stop"
    );

    let errors: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::Error { message } => Some(message.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(errors.len(), 1, "errors: {errors:?}");
    assert!(
        errors[0].starts_with("the runtime stopped this session"),
        "{}",
        errors[0]
    );
    assert!(errors[0].contains("3 consecutive turns"), "{}", errors[0]);
    assert!(
        errors[0].ends_with(&format!("last refusal: {expected_refusal}")),
        "the cut text is the last refusal; got: {}",
        errors[0]
    );
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::Callout { category, title, .. }
            if category == "error" && title == "guard refusal budget exhausted"
    )));
    assert_eq!(outcome, Outcome::Done(StopReason::EndTurn));
}

/// mu-htbz0: a UserMessage buffered while the provider streams must
/// survive a narrow-cancel. The cancel aborts the ASK (Done/Aborted),
/// then the buffered message starts the NEXT ask on its own — no
/// operator re-send. Before the fix, handle_invoke_llm dropped its
/// buffered vec on the OutstandingCancelled return and the caller's
/// queue.clear() lost the message silently.
#[tokio::test]
async fn htbz0_narrow_cancel_during_stream_preserves_buffered_user_message() {
    // Stream 1 hangs (long-running provider call); stream 2 answers the
    // requeued buffered ask.
    let mut q = VecDeque::new();
    q.push_back(MockResponse::Pending);
    q.push_back(MockResponse::Events(vec![
        ProviderEvent::TextDelta("answer to buffered".into()),
        ProviderEvent::Done(assistant_text("answer to buffered")),
    ]));
    let provider = Arc::new(MockProvider {
        responses: Mutex::new(q),
        truncates_over_window: false,
        calls: Default::default(),
    });
    let (events_tx, events_rx) = mpsc::channel(64);
    let approvals: PendingApprovals = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let capability: SessionCapability = Arc::new(Mutex::new(crate::capability::Capability::root()));
    let loop_ = loop_with(
        provider as Arc<dyn Provider>,
        Arc::from("faux"),
        Arc::from("faux"),
        Vec::new(),
        AgentConfig::default(),
        events_tx,
        approvals,
        capability,
    );

    loop_
        .send(AgentInput::UserMessage(user_msg("first ask"), None, None))
        .await
        .expect("send first ask");
    // Let the hanging stream start, then interject + narrow-cancel.
    tokio::time::sleep(Duration::from_millis(50)).await;
    loop_
        .send(AgentInput::UserMessage(
            user_msg("buffered during stream"),
            None,
            None,
        ))
        .await
        .expect("send buffered message");
    loop_
        .send(AgentInput::CancelOutstanding {
            reason: "operator changed direction".into(),
        })
        .await
        .expect("send narrow cancel");

    let events_handle = tokio::spawn(collect_events(events_rx));
    let outcome = loop_.join().await;
    let events = events_handle.await.expect("events drain");

    // The buffered ask completed — the loop ended on its EndTurn, not on
    // the aborted first ask.
    assert_eq!(outcome, Outcome::Done(StopReason::EndTurn));

    let aborted_idx = events
        .iter()
        .position(|e| {
            matches!(
                e,
                AgentEvent::Done {
                    stop_reason: StopReason::Aborted,
                    ..
                }
            )
        })
        .expect("narrow-cancel must emit an Aborted done");
    let buffered_start_idx = events
        .iter()
        .position(|e| {
            matches!(
                e,
                AgentEvent::MessageStart { message: AgentMessage::User { content } }
                    if content.contains("buffered during stream")
            )
        })
        .expect("buffered message must start the next ask instead of vanishing");
    assert!(
        aborted_idx < buffered_start_idx,
        "buffered ask must start AFTER the aborted ask's Done terminus"
    );
    assert!(
        events.iter().any(|e| matches!(
            e,
            AgentEvent::Done {
                stop_reason: StopReason::EndTurn,
                ..
            }
        )),
        "buffered ask must run to its own EndTurn done"
    );
}

/// mu-htbz0, tool-path twin: a UserMessage buffered while a tool runs
/// must survive a narrow-cancel of that tool and start the next ask.
/// Before the fix, ExecuteToolsExit::OutstandingCancelled did not carry
/// the drained inputs and the caller cleared the queue over them.
#[tokio::test]
async fn htbz0_narrow_cancel_during_tool_preserves_buffered_user_message() {
    let (provider, _records) = RecordingProvider::new(vec![
        vec![ProviderEvent::Done(assistant_tool_call(
            "t1",
            "slow",
            json!({}),
        ))],
        vec![
            ProviderEvent::TextDelta("answer to buffered".into()),
            ProviderEvent::Done(assistant_text("answer to buffered")),
        ],
    ]);
    let tools_arc: Vec<Arc<dyn Tool>> = vec![MockTool::delayed(
        "slow",
        "tool result that should not land",
        Duration::from_secs(5),
    )]
    .into_iter()
    .map(|t| Arc::new(t) as Arc<dyn Tool>)
    .collect();
    let (events_tx, mut events_rx) = mpsc::channel(64);
    let approvals: PendingApprovals = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let capability: SessionCapability = Arc::new(Mutex::new(crate::capability::Capability::root()));
    let loop_ = loop_with(
        provider as Arc<dyn Provider>,
        Arc::from("faux"),
        Arc::from("faux"),
        tools_arc,
        AgentConfig::default(),
        events_tx,
        approvals,
        capability,
    );

    loop_
        .send(AgentInput::UserMessage(
            user_msg("start slow tool"),
            None,
            None,
        ))
        .await
        .expect("send first ask");

    let mut events = Vec::new();
    loop {
        let event = timeout(Duration::from_millis(500), events_rx.recv())
            .await
            .expect("timed out waiting for tool start")
            .expect("event channel closed before tool start");
        let saw_tool_start = matches!(
            &event,
            AgentEvent::ToolCallStarted { tool_call_id, .. } if tool_call_id == "t1"
        );
        events.push(event);
        if saw_tool_start {
            break;
        }
    }

    loop_
        .send(AgentInput::UserMessage(
            user_msg("buffered during tool"),
            None,
            None,
        ))
        .await
        .expect("send buffered message");
    loop_
        .send(AgentInput::CancelOutstanding {
            reason: "operator changed direction".into(),
        })
        .await
        .expect("send narrow cancel");

    let events_handle = tokio::spawn(collect_events(events_rx));
    let outcome = loop_.join().await;
    events.extend(events_handle.await.expect("events drain"));

    assert_eq!(outcome, Outcome::Done(StopReason::EndTurn));

    let aborted_idx = events
        .iter()
        .position(|e| {
            matches!(
                e,
                AgentEvent::Done {
                    stop_reason: StopReason::Aborted,
                    ..
                }
            )
        })
        .expect("narrow-cancel must emit an Aborted done");
    let buffered_start_idx = events
        .iter()
        .position(|e| {
            matches!(
                e,
                AgentEvent::MessageStart { message: AgentMessage::User { content } }
                    if content.contains("buffered during tool")
            )
        })
        .expect("buffered message must start the next ask instead of vanishing");
    assert!(
        aborted_idx < buffered_start_idx,
        "buffered ask must start AFTER the aborted ask's Done terminus"
    );
}

/// mu-htbz0, panel round-2 finding (opus-5): the one-stage-later loss. A
/// message buffered during the STREAM is planned into the queue as an
/// `Interject` action; the narrow-cancel then lands during the NEXT
/// stage's tool run, whose own drained vec is empty. The abort arm must
/// salvage the queued Interject (demoted to a fresh ask) rather than
/// `queue.clear()` over it.
#[tokio::test]
async fn htbz0_queued_interject_survives_cancel_one_stage_later() {
    // Turn 1 is gated so the test can buffer a message while the stream
    // is open; it returns a tool call so the buffered message is planned
    // as [ExecuteTools, Interject(B)]. Turn 2 answers B's fresh ask.
    let (provider, gate_tx) = MockProvider::gated_first(
        vec![ProviderEvent::Done(assistant_tool_call(
            "t1",
            "slow",
            json!({}),
        ))],
        vec![vec![
            ProviderEvent::TextDelta("answer to B".into()),
            ProviderEvent::Done(assistant_text("answer to B")),
        ]],
    );
    let tools_arc: Vec<Arc<dyn Tool>> = vec![MockTool::delayed(
        "slow",
        "tool result that should not land",
        Duration::from_secs(5),
    )]
    .into_iter()
    .map(|t| Arc::new(t) as Arc<dyn Tool>)
    .collect();
    let (events_tx, mut events_rx) = mpsc::channel(64);
    let approvals: PendingApprovals = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let capability: SessionCapability = Arc::new(Mutex::new(crate::capability::Capability::root()));
    let loop_ = loop_with(
        Arc::new(provider) as Arc<dyn Provider>,
        Arc::from("faux"),
        Arc::from("faux"),
        tools_arc,
        AgentConfig::default(),
        events_tx,
        approvals,
        capability,
    );

    loop_
        .send(AgentInput::UserMessage(user_msg("first ask"), None, None))
        .await
        .expect("send first ask");
    // Buffer B while the gated stream is open, then release the gate.
    tokio::time::sleep(Duration::from_millis(50)).await;
    loop_
        .send(AgentInput::UserMessage(
            user_msg("B buffered during stream"),
            None,
            None,
        ))
        .await
        .expect("send B");
    gate_tx.send(()).expect("release gate");

    // Wait for the slow tool to start (B is now a queued Interject), then
    // narrow-cancel — this stage's own buffered vec is empty.
    let mut events = Vec::new();
    loop {
        let event = timeout(Duration::from_millis(500), events_rx.recv())
            .await
            .expect("timed out waiting for tool start")
            .expect("event channel closed before tool start");
        let saw_tool_start = matches!(
            &event,
            AgentEvent::ToolCallStarted { tool_call_id, .. } if tool_call_id == "t1"
        );
        events.push(event);
        if saw_tool_start {
            break;
        }
    }
    loop_
        .send(AgentInput::CancelOutstanding {
            reason: "operator changed direction".into(),
        })
        .await
        .expect("send narrow cancel");

    let events_handle = tokio::spawn(collect_events(events_rx));
    let outcome = loop_.join().await;
    events.extend(events_handle.await.expect("events drain"));

    assert_eq!(outcome, Outcome::Done(StopReason::EndTurn));

    let aborted_idx = events
        .iter()
        .position(|e| {
            matches!(
                e,
                AgentEvent::Done {
                    stop_reason: StopReason::Aborted,
                    ..
                }
            )
        })
        .expect("narrow-cancel must emit an Aborted done");
    let b_start_idx = events
        .iter()
        .position(|e| {
            matches!(
                e,
                AgentEvent::MessageStart { message: AgentMessage::User { content } }
                    if content.contains("B buffered during stream")
            )
        })
        .expect("queued Interject must be salvaged into the next ask, not cleared");
    assert!(
        aborted_idx < b_start_idx,
        "salvaged message must start AFTER the aborted ask's Done terminus"
    );
    // Salvage demotes Interject to a fresh ask — B must NOT carry the
    // mid-turn interjection wrapper (the ask it would have interjected
    // into no longer exists).
    assert!(
        !events.iter().any(|e| matches!(
            e,
            AgentEvent::MessageStart { message: AgentMessage::User { content } }
                if content.contains("operator interjection") && content.contains("B buffered")
        )),
        "salvaged input must be a plain fresh ask, not a mid-turn interjection"
    );
}

/// The provider kinds and models a run switched to, in order.
fn switched_models(events: &[AgentEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::ProviderSwitched { new_model, .. } => Some(new_model.to_string()),
            _ => None,
        })
        .collect()
}

/// mu-049: the role's ranks are a CIRCULAR queue. The session starts on
/// rank 1 (b); b caps → the next rank c; c caps → wrap to rank 0 (a),
/// which answers. The walk starts after the route in force, not at rank 0.
#[tokio::test]
async fn mu_049_the_ranks_are_walked_circularly_from_the_route_in_force() {
    let capped = |plan: &str| {
        MockProvider::new(vec![vec![ProviderEvent::UsageLimit(usage_limit(plan, 60))]])
    };
    let a = MockProvider::new(vec![vec![ProviderEvent::Done(assistant_text("from a"))]]);
    let config = AgentConfig {
        fallback_routes: vec![
            fallback_route(a, "openai_codex", "a"),
            // b is the route in force (the loop's own provider below); its
            // entry here is never switched to
            fallback_route(capped("never"), "faux", "faux"),
            fallback_route(capped("plus"), "openrouter", "c"),
        ],
        fallback_role: Some(Arc::from("coding")),
        ..AgentConfig::default()
    };
    let (loop_, events_rx) = spawn_loop(capped("pro"), vec![], config);
    loop_
        .send(AgentInput::UserMessage(user_msg("hello"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let outcome = loop_.join().await;
    let events = events_handle.await.expect("events drain");
    assert_eq!(outcome, Outcome::Done(StopReason::EndTurn));
    assert_eq!(
        switched_models(&events),
        vec!["c", "a"],
        "b → c → wrap to a"
    );
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::AssistantTextFinalized { text } if text == "from a"
    )));
}

/// mu-049: every rank capped → the ask stops, and the error names the
/// role and each model that ran out, so the caller reads an empty account.
#[tokio::test]
async fn mu_049_when_every_rank_caps_the_error_names_the_role_and_the_models() {
    let capped = |plan: &str| {
        MockProvider::new(vec![vec![ProviderEvent::UsageLimit(usage_limit(plan, 60))]])
    };
    let config = AgentConfig {
        fallback_routes: vec![
            fallback_route(capped("never"), "faux", "faux"),
            fallback_route(capped("plus"), "openrouter", "c"),
        ],
        fallback_role: Some(Arc::from("coding")),
        ..AgentConfig::default()
    };
    let (loop_, events_rx) = spawn_loop(capped("pro"), vec![], config);
    loop_
        .send(AgentInput::UserMessage(user_msg("hello"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let _outcome = loop_.join().await;
    let events = events_handle.await.expect("events drain");
    assert_eq!(
        switched_models(&events),
        vec!["c"],
        "c once, then nothing left"
    );
    let err = events
        .iter()
        .find_map(|e| match e {
            AgentEvent::Error { message } => Some(message.clone()),
            _ => None,
        })
        .expect("the ask stops with an error");
    assert!(
        err.contains("no model left in role coding: out of tokens: faux/faux, openrouter/c"),
        "{err}"
    );
    assert!(!err.contains("not runnable"), "{err}");
}

/// mu-049: a rank the daemon could not build (a `claude-oauth` rank — the
/// `claude -p` from the dispatcher) is named apart from the capped ones:
/// it did not run out of tokens, it cannot run in a mu session.
#[tokio::test]
async fn mu_049_an_unrunnable_rank_is_not_reported_as_out_of_tokens() {
    let capped = MockProvider::new(vec![vec![ProviderEvent::UsageLimit(usage_limit(
        "pro", 60,
    ))]]);
    let config = AgentConfig {
        fallback_routes: vec![],
        fallback_role: Some(Arc::from("coding")),
        fallback_unrunnable: vec![Arc::from("claude-oauth/claude-opus-4-8")],
        ..AgentConfig::default()
    };
    let (loop_, events_rx) = spawn_loop(capped, vec![], config);
    loop_
        .send(AgentInput::UserMessage(user_msg("hello"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let _outcome = loop_.join().await;
    let events = events_handle.await.expect("events drain");
    let err = events
        .iter()
        .find_map(|e| match e {
            AgentEvent::Error { message } => Some(message.clone()),
            _ => None,
        })
        .expect("the ask stops with an error");
    assert!(
        err.contains(
            "out of tokens: faux/faux; not runnable in a mu session: claude-oauth/claude-opus-4-8"
        ),
        "{err}"
    );
}

/// mu-049: a switch reports the soft limit IN FORCE — the new route's when
/// known, else what the compaction trigger falls back to — never the capped
/// model's window, so the log's config record follows the switch.
#[tokio::test]
async fn mu_049_a_switch_reports_the_soft_limit_in_force() {
    for (route_soft, spawn_threshold, expect) in [
        (
            0_u64,
            None,
            crate::agent::DEFAULT_COMPACTION_THRESHOLD as u64,
        ),
        (0, Some(90_000_usize), 90_000_u64),
        (120_000, Some(90_000), 120_000),
    ] {
        let capped = MockProvider::new(vec![vec![ProviderEvent::UsageLimit(usage_limit(
            "pro", 60,
        ))]]);
        let next = MockProvider::new(vec![vec![ProviderEvent::Done(assistant_text("ok"))]]);
        let mut route = fallback_route(next, "openrouter", "glm");
        route.context_soft_limit = route_soft;
        let config = AgentConfig {
            fallback_routes: vec![route],
            compaction_threshold: spawn_threshold,
            ..AgentConfig::default()
        };
        let (loop_, events_rx) = spawn_loop(capped, vec![], config);
        loop_
            .send(AgentInput::UserMessage(user_msg("hello"), None, None))
            .await
            .expect("send");
        let events_handle = tokio::spawn(collect_events(events_rx));
        let _outcome = loop_.join().await;
        let events = events_handle.await.expect("events drain");
        let soft = events
            .iter()
            .find_map(|e| match e {
                AgentEvent::ProviderSwitched {
                    context_soft_limit, ..
                } => Some(*context_soft_limit),
                _ => None,
            })
            .expect("a switch");
        assert_eq!(
            soft, expect,
            "route {route_soft}, spawn {spawn_threshold:?}"
        );
    }
}

/// mu-049: a route is built AT THE SWITCH; one that cannot be built then
/// (its credentials went bad since the session was armed) is skipped with
/// its reason, the walk continues to the next rank, and the out-of-ranks
/// error names it apart from the ranks that ran out.
#[tokio::test]
async fn mu_049_a_route_that_fails_to_build_at_the_switch_is_skipped() {
    let capped = MockProvider::new(vec![vec![ProviderEvent::UsageLimit(usage_limit(
        "pro", 60,
    ))]]);
    let mut broken = fallback_route(
        MockProvider::new(vec![vec![ProviderEvent::Done(assistant_text("never"))]]),
        "openai_codex",
        "b",
    );
    broken.build = Arc::new(|| Err("refresh token rotated".to_owned()));
    let good = fallback_route(
        MockProvider::new(vec![vec![ProviderEvent::Done(assistant_text("from c"))]]),
        "openrouter",
        "c",
    );
    let config = AgentConfig {
        fallback_routes: vec![broken.clone(), good],
        fallback_role: Some(Arc::from("coding")),
        ..AgentConfig::default()
    };
    let (loop_, events_rx) = spawn_loop(capped, vec![], config);
    loop_
        .send(AgentInput::UserMessage(user_msg("hello"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let _outcome = loop_.join().await;
    let events = events_handle.await.expect("events drain");
    assert_eq!(switched_models(&events), vec!["c"], "b skipped, c used");
    // the skip is SAID in the switch notice, not only held for the stop
    let summary = events
        .iter()
        .find_map(|e| match e {
            AgentEvent::Callout { category, body, .. } if category == "fallback" => {
                body["summary"].as_str().map(str::to_owned)
            }
            _ => None,
        })
        .expect("a fallback callout");
    assert!(
        summary.contains("continuing on openrouter/c (skipped: openai_codex/b (could not be built at the switch: refresh token rotated))"),
        "{summary}"
    );
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::AssistantTextFinalized { text } if text == "from c"
    )));

    // nothing buildable left: the stop names the build failure apart
    let capped = MockProvider::new(vec![vec![ProviderEvent::UsageLimit(usage_limit(
        "pro", 60,
    ))]]);
    let config = AgentConfig {
        fallback_routes: vec![broken],
        fallback_role: Some(Arc::from("coding")),
        ..AgentConfig::default()
    };
    let (loop_, events_rx) = spawn_loop(capped, vec![], config);
    loop_
        .send(AgentInput::UserMessage(user_msg("hello"), None, None))
        .await
        .expect("send");
    let events_handle = tokio::spawn(collect_events(events_rx));
    let _outcome = loop_.join().await;
    let events = events_handle.await.expect("events drain");
    let err = events
        .iter()
        .find_map(|e| match e {
            AgentEvent::Error { message } => Some(message.clone()),
            _ => None,
        })
        .expect("the ask stops");
    assert!(
        err.contains("out of tokens: faux/faux; not runnable in a mu session: openai_codex/b (could not be built at the switch: refresh token rotated)"),
        "{err}"
    );
}
