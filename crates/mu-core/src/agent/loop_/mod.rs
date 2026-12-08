//! Queue-driven agent loop.
//!
//! See spec mu-003 for the full design. Briefly:
//!
//! - The loop processes `Action`s from a `VecDeque`.
//! - External callers push `AgentInput` via `AgentLoop::send`; the
//!   loop wraps them as `Action::External` and processes in order.
//! - Long-running actions (`InvokeLlm`, `ExecuteTools`) `select!`
//!   between their own work and `input_rx.recv()`, buffering
//!   `UserMessage`s for later and short-circuiting on `Cancel`.
//! - Termination via no-tool-calls assistant message, iteration cap,
//!   `Cancel`, or unrecoverable error.

// Submodules
mod autonomy;
mod compaction_integration;
mod execute_tools;
mod invoke;

// Re-exports
pub use autonomy::RunMode;
pub use execute_tools::TOOL_HISTORY_WINDOW;

// Internal module imports
use execute_tools::ToolHistory;

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::capability::{AutonomyCapability, Capability};
use crate::command_journal::CommandTicket;
use crate::context::rope::SpanText;
use crate::context::{
    CompactionTrigger, ProjectContext, ProjectionTarget, ProviderMessages, RetainedRope,
};

/// mu-kgu.4: default compaction threshold in tokens. Matches the
/// Anthropic API's documented automatic-compaction trigger (150k
/// input tokens) so a session that opts into a real compaction
/// policy without specifying a threshold experiences the same
/// trigger shape as Claude Code's native compaction.
pub const DEFAULT_COMPACTION_THRESHOLD: usize = 150_000;

/// mu-wsgx: structural overhead added to the raw renderer estimate
/// when no feedback anchor is available (first call of a session, or
/// first call after the rope lineage changed). Covers what the rope
/// estimate is structurally blind to: system content sent outside
/// the rope (the effective-prompt time line) and per-message /
/// per-tool-schema request framing.
///
/// Sized from the measured gap on session c76f6949 (sonnet, 61–67
/// calls): linear fit `gap = 7,612 + 0.121 × estimate`. The constant
/// half is this overhead; the multiplicative 12.1% residual is
/// tokenizer bias (chars/4 vs Anthropic BPE), which the feedback
/// anchor absorbs from call 2 onward (median |error| 316 tokens vs
/// 20,982 for the raw estimate) — so it is deliberately NOT applied
/// here. Operator decision on mu-wsgx: no tokenizer dependency;
/// better is the enemy of good.
const ESTIMATE_FALLBACK_OVERHEAD_TOKENS: usize = 8_000;

/// mu-wsgx: feedback anchor — pairs the provider-reported prompt
/// total of the most recent model call (via the stamped
/// [`UsageSemantics::prompt_total`]) with the renderer estimate of
/// the rope that was sent on that same call. The compaction-trigger
/// measure is then `actual + (current_estimate − anchor_estimate)`:
/// exact provider accounting for everything already sent, chars/4
/// only for the (small) delta of new spans — self-calibrating across
/// providers with zero tokenizer dependency.
///
/// [`UsageSemantics::prompt_total`]: crate::agent::capabilities::UsageSemantics::prompt_total
struct FeedbackAnchor {
    /// Exact prompt total the provider reported for the last call.
    actual_prompt_total: u64,
    /// Renderer estimate of the rope sent on that same call.
    rope_estimate: usize,
}

/// mu-wsgx: the compaction-trigger measure. With a valid anchor,
/// predict the next prompt total from provider feedback plus the
/// estimate delta of spans added since. Without one — first call, or
/// the rope SHRANK below the anchor's estimate (a compaction landed
/// between, changing the lineage; the anchor's actual would
/// over-predict) — fall back to the raw estimate plus the structural
/// overhead constant.
fn predicted_prompt_total(anchor: Option<&FeedbackAnchor>, rope_estimate: usize) -> usize {
    match anchor {
        Some(a) if rope_estimate >= a.rope_estimate => {
            a.actual_prompt_total as usize + (rope_estimate - a.rope_estimate)
        }
        _ => rope_estimate + ESTIMATE_FALLBACK_OVERHEAD_TOKENS,
    }
}

fn nonzero_usize(value: u64) -> Option<usize> {
    (value > 0).then_some(value as usize)
}

fn over_window_prompt_error(
    truncates_over_window: bool,
    provider_kind: &str,
    model: &str,
    predicted_input_tokens: usize,
    output_reserve_tokens: usize,
    context_hard_limit: Option<usize>,
) -> Option<String> {
    // mu-w8ap: some providers silently truncate over-window prompts instead
    // of rejecting them (ollama clips to num_ctx and returns a one-token
    // "length" reply; llama-server/vLLM context-shift similarly). Hosted
    // APIs generally reject over-window requests themselves, and this
    // tokenizer-free estimate is intentionally conservative rather than
    // exact; fail closed only for providers that otherwise fail open —
    // advertised via `ProviderCapabilities::truncates_over_window_prompts`
    // (mu-z0jb; previously a `provider_kind.starts_with("ollama")` match,
    // which left other fail-open lanes like vllm/llama-server unprotected).
    if !truncates_over_window {
        return None;
    }
    let hard = context_hard_limit?;
    let send_total = predicted_input_tokens.saturating_add(output_reserve_tokens);
    if send_total <= hard {
        return None;
    }
    Some(format!(
        "prompt exceeds {provider_kind}/{model} context window before dispatch: \
         estimated input {predicted_input_tokens} tokens + reserved output \
         {output_reserve_tokens} tokens = {send_total}, hard window {hard}. \
         Refusing instead of letting {provider_kind} silently truncate the prompt."
    ))
}
use crate::protocol::{
    ApprovalDecision, ApprovalResolvedBy, AttentionReason, AutonomousIterationOutcome,
    AutonomousTerminationReason, AutonomyOptions,
};

use super::provider::Provider;
use super::tool::{Tool, ToolSpec};
use super::types::Usage;
use super::types::{AgentMessage, AssistantMessage, ContentBlock, StopReason, ToolCall};

// Use these types from submodules internally
use compaction_integration::CompactionBaseline;
use execute_tools::{handle_execute_tools, ExecuteToolsExit};
use invoke::handle_invoke_llm;

/// Map of outstanding `session.input_required` prompts, keyed by
/// `request_id`. Owned by the daemon's `Sessions` registry but
/// shared with the AgentLoop so it can both insert pending approvals
/// (before emitting `AgentEvent::InputRequired`) and have its
/// counterpart in the daemon's dispatch handler take entries out
/// when responses arrive.
pub type PendingApprovals = Arc<Mutex<HashMap<String, oneshot::Sender<ApprovalDecision>>>>;

/// Shared handle to the session's `Capability` (mu-033). Wrapped in
/// a `Mutex` so the agent loop can both check it (read) and consume
/// tool-call budget (mutate). The Arc lets the daemon's
/// `Sessions::insert` and the AgentLoop hold the same instance.
pub type SessionCapability = Arc<Mutex<Capability>>;

/// External inputs callers push to a running agent loop.
#[derive(Clone)]
pub enum AgentInput {
    /// Add a message to the conversation. Loop runs the LLM after.
    ///
    /// spec mu-046 WP4: the second field is the optional receipt
    /// ticket minted by the ingest pipeline when this message arrived
    /// as a journaled `ask_session` command. The loop collects tickets
    /// per ask and carries them out on the terminal
    /// [`AgentEvent::Done`], where the forwarder writes the
    /// `CommandSucceeded`/`CommandFailed` receipt into the session's
    /// event log with explicit pairing (no side tables). `None` for
    /// internal/synthetic messages (tools, tests, autonomy
    /// continuations).
    ///
    /// mu-vcbm: the third field is the per-turn reasoning-effort
    /// selection that arrived with this ask (`/effort` →
    /// `AskSessionRequest.effort`). `Some(level)` updates the session's
    /// standing effort STICKILY (it persists for subsequent turns until
    /// changed again); `None` leaves the standing effort untouched.
    /// Synthetic/internal user messages pass `None`.
    UserMessage(AgentMessage, Option<Box<CommandTicket>>, Option<Arc<str>>),
    /// Stop. In-flight provider stream and tool execution are
    /// cancelled; loop returns `Outcome::Cancelled`.
    Cancel,
    /// Narrow-cancel (mu-035 Phase C): abort the current provider
    /// stream / tool dispatch, emit a Done(Aborted) for the ask, but
    /// keep the session alive for subsequent ask_sessions. Distinct
    /// from `Cancel`, which terminates the entire agent loop.
    CancelOutstanding { reason: String },
    /// mu-lzkv6: drop the session's conversation history and tool-call
    /// memory IN PLACE — session id, event log, WAL, grants, and system
    /// prompt all stay (prompt + tool schemas are assembled per-request,
    /// so the next ask starts launch-time fresh). The event log records
    /// a ContextCleared marker; continuation/resume projections restart
    /// history from the latest marker, so past events stay on disk and
    /// queryable without re-entering the model's context.
    ClearContext { reason: String },
    /// mu-036 Phase B: transition the session into RunMode::Autonomous
    /// with `goal` + `options`. The daemon's
    /// `handle_start_autonomous` constructs this after checking the
    /// session's `AutonomyCapability::Allowed` (INV-1). The agent
    /// loop re-checks defensively and reads enforced bounds from
    /// the session's `Capability`, not from `options` (INV-2).
    StartAutonomous {
        goal: String,
        options: AutonomyOptions,
    },
    /// mu-036 Phase C (mu-7zn): park the autonomous loop until
    /// `wake_at_unix_ms` (wall-clock). The daemon's
    /// `handle_schedule_wakeup` constructs this after checking the
    /// session's `AutonomyCapability::Allowed { allow_schedule_wakeup:
    /// true }` and resolving `sleep_for_ms` to an absolute time.
    /// Honored only while the session is in `RunMode::Autonomous`; on
    /// wake the loop resumes at iteration N+1 with `reason` as the
    /// motivation (INV-5: no model/tool budget consumed while parked).
    ScheduleWakeup {
        wake_at_unix_ms: u64,
        reason: String,
    },
    /// mu-k56u: replace the provider between turns. The loop swaps
    /// its local provider variable and emits a ProviderSwitched event.
    /// Carries provider_kind + model alongside the provider instance
    /// because the Provider trait doesn't expose the model name.
    SwitchProvider {
        provider: Arc<dyn Provider>,
        provider_kind: Arc<str>,
        model: Arc<str>,
        /// mu-ub6q: the new model's output budget, so the loop re-reserves
        /// compaction headroom on a model switch. Resolved from the route
        /// catalog by the daemon's `handle_set_route`. `0` ⇒ no reservation.
        max_output_tokens: usize,
        /// mu-ub6q: the new model's soft limit. The loop stores it to
        /// `live_context_soft_limit` IN THE SAME handler that applies
        /// `max_output_tokens`, so a switch updates both halves of the
        /// effective trigger atomically (from the loop's view) — a queued
        /// turn can never pair the new reservation with the old soft
        /// limit. `0` ⇒ unset (loop falls back to config/default), as at
        /// creation.
        context_soft_limit: u64,
        /// mu-w8ap: the new model's hard send window. `0` ⇒ unknown / do
        /// not preflight. Used only for providers known to silently truncate
        /// over-window prompts (ollama first).
        context_hard_limit: u64,
    },
    /// mu-slat Phase 2: a mailbox message arrived for this session.
    /// Injected by the mailbox.post handler when the target is a live
    /// session. The loop synthesizes a UserMessage and queues InvokeLlm
    /// so the LLM can read and act on it.
    MailboxMessage {
        from_session_id: String,
        message_kind: String,
        subject: String,
        seq: u64,
    },
    /// mu-watch-tool-wakeup-o03p: a watched command (registered via the
    /// `watch` tool) has exited (or timed out and was killed). This is
    /// the EVENT sibling of `ScheduleWakeup`'s TIMER: where the timer
    /// resumes an autonomous run at N+1 after a wall-clock delay, this
    /// wakes the session — autonomous OR idle — the moment a process
    /// it was waiting on finishes. Injected by the watch tool's
    /// background task over the same input channel (the "wakeup
    /// channel", spec mu-036 line 59), NOT a parallel bespoke path. The
    /// loop synthesizes a UserMessage from `note` + `summary` and queues
    /// InvokeLlm so the result lands as the next turn's motivation. A
    /// timed-out / killed watch still sends this (with a killed status)
    /// so silence is impossible: a watch that dies is indistinguishable
    /// from one still running unless it always wakes the model.
    WatchCompleted {
        /// The model-supplied label for the watch (e.g. "CI for PR 42").
        note: String,
        /// Human-readable result: exit status line + output tail.
        summary: String,
    },
    /// mu-dialogue-inbound-wakeup: an inbound dialogue message addressed
    /// to this session arrived on a dialogue/mailbox receive path. This is
    /// the transport-agnostic wake seam: v1 push delivery should feed this
    /// over the same input channel — the "wakeup channel" — as
    /// `WatchCompleted` / `MailboxMessage`. The loop synthesizes a User
    /// message carrying `from` + `content` INLINE and queues InvokeLlm so
    /// the message lands directly as the woken turn's motivation, whether
    /// the session was idle (parked on `input_rx.recv`) or mid-run (queued
    /// behind the current work).
    DialogueMessage {
        /// The peer id that sent the message (e.g. "cc:abcd").
        from: String,
        /// The message body.
        content: String,
    },
}

impl std::fmt::Debug for AgentInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UserMessage(m, ticket, effort) => f
                .debug_tuple("UserMessage")
                .field(m)
                .field(&ticket.as_ref().map(|t| t.command_event_id))
                .field(effort)
                .finish(),
            Self::Cancel => write!(f, "Cancel"),
            Self::CancelOutstanding { reason } => f
                .debug_struct("CancelOutstanding")
                .field("reason", reason)
                .finish(),
            Self::ClearContext { reason } => f
                .debug_struct("ClearContext")
                .field("reason", reason)
                .finish(),
            Self::StartAutonomous { goal, options } => f
                .debug_struct("StartAutonomous")
                .field("goal", goal)
                .field("options", options)
                .finish(),
            Self::ScheduleWakeup {
                wake_at_unix_ms,
                reason,
            } => f
                .debug_struct("ScheduleWakeup")
                .field("wake_at_unix_ms", wake_at_unix_ms)
                .field("reason", reason)
                .finish(),
            Self::SwitchProvider {
                provider_kind,
                model,
                ..
            } => {
                write!(f, "SwitchProvider({provider_kind}/{model})")
            }
            Self::MailboxMessage {
                from_session_id,
                seq,
                ..
            } => {
                write!(f, "MailboxMessage(from={from_session_id}, seq={seq})")
            }
            Self::WatchCompleted { note, .. } => {
                write!(f, "WatchCompleted(note={note})")
            }
            // Avoid dumping the full message body in Debug output.
            Self::DialogueMessage { from, .. } => {
                write!(f, "DialogueMessage(from={from})")
            }
        }
    }
}

/// Output events emitted by the loop. Mirrors mu-001's `session.*`
/// notifications in shape; mu-coding does the typed-enum → JSON-RPC
/// translation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AgentEvent {
    AgentStart,
    TurnStart,
    /// mu-lzkv6: the loop applied a ClearContext input — history and
    /// tool memory dropped, session continuous. The forwarder appends
    /// the durable ContextCleared marker from this.
    ContextCleared {
        reason: String,
    },
    MessageStart {
        message: AgentMessage,
    },
    TextDelta {
        delta: String,
    },
    /// Streaming reasoning chunk (Anthropic extended thinking, ollama
    /// reasoning models). Mirrors `TextDelta`; the forwarder maps it to a
    /// `session.thinking_delta` notification. Inbound/display only — thinking
    /// is never echoed back TO the model (spec mu-044).
    ThinkingDelta {
        delta: String,
    },
    /// Streaming complete — provider returned its final assistant message with the
    /// final assembled text. Fires before MessageEnd and before session.done,
    /// allowing clients to swap from streaming-text accumulator to finalized
    /// text atomically. The text here matches what will appear in the durable
    /// AssistantMessageEvent. See mu-wk2.
    AssistantTextFinalized {
        text: String,
    },
    /// Reasoning complete — the finalized thinking text from the provider's
    /// assembled `ContentBlock::Thinking` blocks. Mirror of
    /// `AssistantTextFinalized` (mu-wk2) for the thinking channel: lets a
    /// client swap its streaming-thinking accumulator for authoritative
    /// reasoning text. The loop only emits it when the turn actually produced
    /// thinking (non-empty), so text-only turns are unchanged on the wire.
    AssistantThinkingFinalized {
        text: String,
    },
    ToolCallStarted {
        tool_call_id: String,
        tool_name: String,
        arguments: serde_json::Value,
        /// mu-09z5y: [`crate::agent::Tool::working_dir`] of the tool the call
        /// is dispatched to, read before the gates (so a refused call still
        /// carries it). `None` for tools that spawn nothing and for
        /// tombstones of calls cancelled before dispatch.
        cwd: Option<std::path::PathBuf>,
    },
    /// Streaming partial tool call (Anthropic tool_use streamed args). The
    /// provider emits the tool name on the block start and argument fragments
    /// as they arrive; the forwarder maps this to `session.tool_call_delta`.
    /// `ToolCallStarted` remains the authoritative fully-assembled call.
    ToolCallDelta {
        tool_call_id: String,
        name_delta: Option<String>,
        arguments_delta: Option<String>,
    },
    ToolCallCompleted {
        tool_call_id: String,
        content: String,
        is_error: bool,
    },
    MessageEnd {
        message: AgentMessage,
    },
    /// mu-roz1e: a driver input (operator UserMessage, watch completion,
    /// dialogue message, or mailbox message) arrived DURING an active
    /// response (buffered at a turn boundary or during the provider stream)
    /// and was injected into the current ask's context instead of being
    /// deferred to a fresh ask. The model sees it on the next iteration. The
    /// forwarder maps this to no wire notification and no separate durable
    /// row (the message is already recorded via `MessageEnd` → `UserMessage`).
    Interjected {
        message: AgentMessage,
    },
    TurnEnd,
    Done {
        stop_reason: StopReason,
        turn_count: u32,
        /// Aggregated token usage across this ask_session's turns.
        /// `None` if no provider in the chain reported usage.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<Usage>,
        /// Wall time from the first turn's start to this Done emit.
        /// Captures multi-turn tool-use loops; resets per ask_session.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        elapsed_ms: Option<u64>,
        /// spec mu-046 WP4: tickets of the journaled `ask_session`
        /// commands this Done terminates. The forwarder writes one
        /// session-log receipt per ticket (`CommandSucceeded` on a
        /// normal stop, `CommandFailed` on `Aborted`/`Error`). Empty
        /// for non-command asks; never serialized to the wire (the
        /// wire `session.done` is the separate `DoneEvent`, and the
        /// durable `EventPayload::Done` drops this field too — the
        /// receipt rows carry the correlation instead).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        command_receipts: Vec<CommandTicket>,
    },
    Error {
        message: String,
    },
    /// Catch-all "the agent says something notable" event. See spec
    /// mu-016. Free-form `category`/`theme`. The forwarder
    /// translates to `session.callout` notifications, where this
    /// field becomes the wire-level `kind`.
    ///
    /// (We use `category` here because AgentEvent's serde tag is
    /// already named `kind` — the discriminator. The wire surface
    /// in mu-001's `CalloutEvent` keeps the user-facing `kind` name.)
    Callout {
        category: String,
        title: String,
        /// Either a JSON string (text body) or any structured value.
        /// Body shape is preserved end-to-end; the wire layer (mu-001's
        /// `CalloutBody`) interprets it as Text-or-Structured at
        /// translation time.
        body: serde_json::Value,
        theme: Option<String>,
        context_refs: Vec<String>,
    },
    /// A tool whose policy is `PermissionLevel::Ask` is about to
    /// dispatch; the agent loop is blocked waiting for a
    /// `session.respond_to_input_required` matching `request_id`
    /// before it proceeds. See spec mu-029.
    InputRequired {
        request_id: String,
        tool_call_id: String,
        tool_name: String,
        arguments: serde_json::Value,
        summary: String,
        /// mu-051 P8c: when the gate denies the prompt as a timeout, Unix
        /// ms: the same deadline its timer waits for, fixed once when the
        /// prompt is raised. None when it waits for an answer however long.
        expires_at_ms: Option<u64>,
    },
    /// mu-051 P8a: the `InputRequired` prompt `request_id` is settled:
    /// answered, timed out, or ended by a cancel, another input, or the
    /// session closing. Emitted once per prompt, before the gate acts on
    /// `decision`.
    InputResolved {
        request_id: String,
        decision: ApprovalDecision,
        by: ApprovalResolvedBy,
    },
    /// mu-051 P8b: the session wants the operator (spec §10). Emitted
    /// after the `InputRequired` it concerns, in a session whose approver
    /// is interactive.
    Attention {
        reason: AttentionReason,
        summary: String,
        request_id: Option<String>,
    },
    /// Prompt assembly snapshot. Emitted by the agent loop BEFORE
    /// each `provider.stream()` call. The forwarder lands it in
    /// the durable event log as `EventPayload::ContextAssembly`.
    /// See spec mu-032 and
    /// `specs/architecture/event-sourced-context.md`.
    ///
    /// mu-fb0: the loop now assembles a `RetainedRope` from the
    /// session state and projects it through the provider's
    /// `ProviderRenderer` + `CacheStrategy` before each stream call.
    /// The optional `renderer` / `cache_strategy` / `span_count` /
    /// `cache_boundary_count` / `first_span_ids` fields carry rope-
    /// derived provenance. All defaults serde-skip so pre-mu-fb0
    /// fixtures remain byte-for-byte stable.
    ContextAssembly {
        model_call_id: u32,
        message_count: u32,
        user_message_count: u32,
        assistant_message_count: u32,
        tool_result_count: u32,
        tool_count: u32,
        /// mu-heqf: total + per-`SpanKind` token estimate of the
        /// rope as rendered for this call (post-compaction when one
        /// ran), under the renderer's own measure — the same scale
        /// the compaction trigger uses. The forwarder lands it in
        /// the durable `ContextAssembly` payload so "what does the
        /// rope hold?" is answerable from the JSONL.
        context_sizes: Option<crate::context::ContextSizes>,
        /// mu-fb0: provider's `renderer().provider_label()`-style tag.
        /// Surfaces which `ProviderRenderer` projected the rope for
        /// this call (e.g., `"anthropic"`, `"faux"`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        renderer: Option<String>,
        /// mu-fb0: the cache-strategy identifier in use. Currently
        /// equal to `renderer` (each provider supplies a paired
        /// renderer + strategy), but reported separately so future
        /// A/B-tested strategies over the same renderer are
        /// distinguishable.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_strategy: Option<String>,
        /// mu-fb0: total spans in the projected rope (system + tool
        /// schemas + messages). Differs from `message_count`, which
        /// counts conversational turns only.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        span_count: Option<u32>,
        /// mu-fb0: number of `CacheBoundary` positions the strategy
        /// placed. 0 for `NoCacheStrategy`; up to 1 for
        /// `AnthropicCacheStrategy` v1.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_boundary_count: Option<u32>,
        /// mu-fb0: first N (cap 5) span ids of the rope. Lets
        /// consumers identify which spans entered the prompt without
        /// requiring the full rope dump (per spec line 191 — span
        /// identity + reason_included form the source map).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        first_span_ids: Vec<String>,
        /// mu-814o: blake3 digest (16 hex) of the RENDERED cacheable
        /// prefix — role + content of every message up to the last
        /// cache boundary. A change between consecutive calls with no
        /// compaction = the prefix mutated = full cache invalidation.
        /// `None` when the strategy placed no boundaries.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prefix_hash: Option<String>,
        /// mu-814o: per-span `"<id>=<blake3 8hex>"` digests of ROPE
        /// content over the same prefix range — names WHICH span
        /// mutated. See `context::cache::prefix_forensics` for the
        /// diagnosis table.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        prefix_span_hashes: Vec<String>,
    },
    /// mu-kgu.4: a [`CompactionPolicy`] just produced a new rope
    /// because the pre-render token estimate crossed the configured
    /// threshold. Emitted BEFORE the matching `ContextAssembly` —
    /// the rope `ContextAssembly` reports for that turn is the
    /// POST-compaction rope, so the two events together describe
    /// "what was compacted" and "what was rendered."
    ///
    /// Carries the full per-span audit log (mu-za92): the
    /// [`CompactionDecision`]s say exactly which spans were kept,
    /// dropped (and why), or summarized. Pre-mu-za92 this event
    /// carried only a count and the audit lived solely on the
    /// in-memory rope log — which vanishes on process exit; the
    /// forwarder now lands the decisions in the durable session
    /// event log so "what disappeared and why?" survives restarts.
    ///
    /// [`CompactionPolicy`]: crate::context::CompactionPolicy
    /// [`CompactionDecision`]: crate::context::CompactionDecision
    CompactionAssembly {
        /// Same call counter as the matching [`ContextAssembly`]
        /// event — lets consumers join the two by model_call_id.
        model_call_id: u32,
        /// Short policy identifier reported by
        /// `Provider::compaction_policy().policy_label()` (default:
        /// the trait-object's type-name suffix; concrete policies can
        /// override). Surfaces "which policy ran" in the event stream.
        policy_id: String,
        /// Renderer-estimated token count of the rope BEFORE
        /// compaction. mu-wsgx: the threshold check itself compares
        /// a feedback-predicted prompt total (see
        /// [`predicted_prompt_total`]); this field stays on the
        /// renderer-estimate scale, describing the rope.
        tokens_before: usize,
        /// Renderer-estimated token count of the post-compaction
        /// rope. May exceed `target_tokens` — policies are
        /// best-effort. See [`CompactionPolicy::compact`] doc.
        ///
        /// [`CompactionPolicy::compact`]: crate::context::CompactionPolicy::compact
        tokens_after: usize,
        /// The policy's per-span audit log: kept / dropped(reason) /
        /// summarized / failed(reason), one entry per touched span.
        /// Empty means the policy returned identity (e.g., the
        /// fail-closed path); the loop still emits this event so
        /// the operator sees that compaction was attempted.
        ///
        /// [`CompactionDecision`]: crate::context::CompactionDecision
        decisions: Vec<crate::context::CompactionDecision>,
        /// Wall-clock duration of `policy.compact()` in milliseconds.
        wall_clock_us: u64,
        /// mu-a79g: the feedback-predicted prompt total (mu-wsgx) the
        /// threshold check compared — what made this compaction fire.
        predicted_tokens: usize,
        /// mu-a79g: the soft-limit-derived compaction threshold in
        /// effect for this turn.
        compaction_threshold: usize,
        /// mu-a79g: the mu-ub6q output headroom reserved from the
        /// threshold (`min(max_output, threshold/2)`). The effective
        /// trigger point is `compaction_threshold - output_reserve`;
        /// recording all three makes the event self-describing — a
        /// consumer reconstructs and validates the trigger without
        /// re-deriving the loop's inputs.
        output_reserve: usize,
    },
    /// Provider-call lifecycle marker (mu-035 Phase A). Emitted on
    /// state transitions; Phase B will additionally emit periodic
    /// ticks while in non-streaming waits so a stalled provider
    /// remains visible to a watching client.
    ///
    /// The forwarder translates this to `session.provider_status`
    /// notifications.
    ///
    /// Field is `state` (not `kind`) because the enum's serde tag is
    /// already `kind` (the variant discriminator); reusing the name
    /// causes a serde naming collision.
    ProviderStatus {
        state: crate::protocol::ProviderStatusKind,
        /// Unix milliseconds the session entered this state.
        started_at_unix_ms: u64,
        /// Milliseconds since `started_at_unix_ms` at emit time.
        elapsed_ms: u64,
        /// Cumulative bytes from the provider's stream so far on
        /// this call. None when not meaningful.
        bytes_received: Option<u64>,
        /// Set only when `state` is ToolExecuting or AwaitingToolResult.
        tool_call_id: Option<String>,
    },
    /// mu-036 Phase B: autonomous-mode iteration just started.
    /// `iteration` is 1-indexed across the run; `motivation` is a
    /// one-sentence reason (for iteration 1, the goal itself; for
    /// post-wakeup, the wake reason).
    AutonomousIterationStarted {
        iteration: u32,
        motivation: String,
    },
    /// mu-036 Phase B: autonomous-mode iteration ended. `outcome`
    /// tells the consumer whether the loop continues, exits, errors,
    /// or escalates.
    AutonomousIterationCompleted {
        iteration: u32,
        outcome: AutonomousIterationOutcome,
    },
    /// mu-036 Phase C (mu-7zn): the autonomous loop parked itself via
    /// `session.schedule_wakeup` until `wake_at_unix_ms` (wall-clock).
    /// Durable-only: maps to `EventPayload::AutonomousScheduledWakeup`
    /// in the event log. mu-036's wire-notification surface does not
    /// include a scheduled-wakeup method, so the forwarder emits no
    /// notification for it (the next `AutonomousIterationStarted` on
    /// wake carries `reason` as its motivation, which clients observe).
    AutonomousScheduledWakeup {
        wake_at_unix_ms: u64,
        reason: String,
    },
    /// mu-036 Phase B: autonomous-mode loop terminated. Always the
    /// final autonomy event for a run (INV-7). Session returns to
    /// RunMode::Idle and is addressable via ask_session again.
    AutonomousTerminated {
        reason: AutonomousTerminationReason,
    },
    /// mu-048: `calls` requests the provider accepted ran under an armed
    /// spend ceiling without reporting usage (a completed response with
    /// none, or an accepted stream that broke before its usage frame).
    /// The session's spend is unknown from here on and the meter is
    /// locked; the durable copy (`EventPayload::SpendUnaccounted`) is what
    /// makes the lock survive a resume — the log's cost projection prices
    /// as unknown from this event, and a restored meter locks on that.
    SpendUnaccounted {
        calls: u32,
    },
    /// mu-049: the lane in force reported its subscription usage cap.
    /// Durable (`EventPayload::ProviderUsageLimit`) so caps can be
    /// counted per lane per day and the reset window seen; emitted
    /// before any fallback switch, so a session that fell back and one
    /// that ended both record the cap.
    ProviderUsageLimit {
        provider_kind: Arc<str>,
        model: Arc<str>,
        plan_type: Option<String>,
        resets_in_seconds: Option<u64>,
    },
    /// mu-k56u: provider/model switched mid-session. Emitted by the
    /// agent loop after replacing its local provider. The forwarder
    /// translates to `EventPayload::ProviderSwitched`.
    ProviderSwitched {
        old_provider_kind: Arc<str>,
        old_model: Arc<str>,
        new_provider_kind: Arc<str>,
        new_model: Arc<str>,
        /// mu-rf9x: the NEW provider's token-accounting convention,
        /// re-registered at the switch so durable-log readers can
        /// interpret usage records from this point on.
        usage_semantics: crate::agent::capabilities::UsageSemantics,
        /// mu-049: the new route's output budget and hard limit (`0` =
        /// unknown), and the soft limit now IN FORCE — the route's, or the
        /// compaction trigger's fallback when the route's is unknown — as
        /// the switch applied them.
        max_output_tokens: usize,
        context_soft_limit: u64,
        context_hard_limit: u64,
    },
}

#[derive(Clone)]
pub struct AgentConfig {
    /// Cap on assistant-message turns. The loop emits
    /// `AgentEvent::Done(EndTurn)` and returns `Outcome::IterationCap`
    /// when this is reached. Default 20.
    ///
    /// Set to `None` to disable the iteration cap entirely.
    pub max_turns: Option<u32>,
    /// mu-n48: optional system prompt forwarded to every
    /// `Provider::stream` call in this session. None ⇒ no system
    /// content sent (pre-mu-n48 behavior). When set, providers render
    /// it appropriately (Anthropic top-level `system` field, OpenAI-
    /// style prepended {role:"system"} message), and Anthropic
    /// additionally tags it `cache_control: ephemeral` to amortize
    /// its tokens across asks in the session.
    ///
    /// Backing storage is [`SpanText`] (`Arc<str>` via the mu-yqeq.2
    /// per-type alias) so the daemon pays one allocation when building
    /// the config rather than re-allocating on each rope-build cycle.
    /// The conversion from the wire-layer `Option<String>` happens at
    /// the daemon's session-creation site
    /// ([`crates/mu-coding/src/serve/handlers/session.rs`]).
    pub system_prompt: Option<SpanText>,
    /// mu-kgu.4: per-session token threshold above which the agent
    /// loop dispatches `Provider::compaction_policy().compact(...)`
    /// on the rope before each provider call. `None` uses
    /// [`DEFAULT_COMPACTION_THRESHOLD`] (150k tokens). mu-wsgx: the
    /// check compares a feedback-predicted prompt total — the
    /// provider's exact reported total for the previous call plus the
    /// renderer-estimated delta of spans added since (see
    /// [`predicted_prompt_total`]); before any usage feedback it is
    /// the raw renderer estimate plus a structural-overhead constant.
    /// Policies that don't trigger (e.g. `NoCompactionPolicy`) return
    /// identity and the loop proceeds with the original rope —
    /// compaction failure never blocks a turn.
    pub compaction_threshold: Option<usize>,
    /// mu-ub6q: the model's max output-token budget, reserved as
    /// headroom in the compaction trigger. A request sends the input
    /// AND lets the model generate up to this many tokens on top; both
    /// must fit the context window. The trigger therefore fires when
    /// `predicted_input + max_output_tokens` crosses
    /// [`Self::compaction_threshold`], i.e. while the input still leaves
    /// room for the output — not only when the input alone crosses it.
    /// Without this reservation a soft limit set at (or near) the
    /// model's window is unreachable: input+output overflows and the
    /// provider errors mid-stream before the input-only predicted total
    /// can cross the threshold, so compaction never fires. `0` ⇒ no
    /// reservation (pre-mu-ub6q behavior; tests and unknown routes rely
    /// on this default). This is the *creation-time* seed: the loop
    /// tracks the live value in `current_max_output_tokens` and updates
    /// it on every `SwitchProvider`, so a mid-session model switch
    /// re-reserves the new model's output budget.
    pub max_output_tokens: usize,
    /// mu-w8ap: model/provider hard context window used for pre-dispatch
    /// over-window refusal on providers that silently truncate (ollama).
    /// None ⇒ unknown / no preflight.
    pub context_hard_limit: Option<usize>,
    /// mu-phl v0 (bead mu-vm81): pre-built recall context to inject at
    /// session start. Built by the daemon at create-session time
    /// (see `crates/mu-coding/src/serve/handlers/session.rs`) so the
    /// agent loop's hot path stays free of subprocess spawning or
    /// filesystem walks. `None` ⇒ no injection (pre-mu-phl behavior;
    /// tests rely on this default).
    ///
    /// The bundled items land as `MemoryInjection` / `FileLoad` spans
    /// in the stable cacheable prefix of the rope, between the System
    /// span and the ToolSchema spans, via
    /// [`crate::context::assemble_rope_with_context`].
    pub project_context: Option<ProjectContext>,
    /// Override the provider's default compaction policy. When Some,
    /// the agent loop uses this policy instead of
    /// `provider.compaction_policy()`. Wired from daemon config's
    /// `compaction.default_policy` at session creation.
    pub compaction_policy_override: Option<Arc<dyn crate::context::compaction::CompactionPolicy>>,
    /// mu-mh4: pre-seeded conversation history for a RESUMED (forked)
    /// session. Empty for a fresh session (the default). When a session
    /// is born as a fork-at-tail of a dead predecessor (`mu --resume` /
    /// `session.resume`), the daemon projects the predecessor's event
    /// log to its last clean boundary
    /// ([`crate::agent::continuation::project_strict`]) and hands the
    /// resulting [`AgentMessage`] history here, so the resumed loop
    /// starts mid-conversation rather than empty. The resume handler also
    /// persists the same provider-sendable base as `ContinuationSeeded` in the
    /// new head's log, making repeated resume independent of process memory.
    pub seed_messages: Vec<AgentMessage>,
    /// mu-uz0n: implicit capability discovery. When `Some`, each turn
    /// the loop ranks the last user-role message (operator ask or
    /// autonomous iteration motivation) through the same lexical
    /// ranking the `discover` tool uses and injects the top-N as a
    /// compact transient hint span right after that user span — see
    /// [`crate::context::capability_hints`] for the sizing and cache
    /// discipline. `None` (the default) ⇒ feature off; wired by the
    /// daemon from `[index].discover_injection` at session creation.
    pub discover_hints: Option<crate::context::capability_hints::DiscoverHints>,
    /// Prompt-time kx document-index hints. When `Some`, each turn the loop
    /// runs the last user message through `agent kx recall` and injects a small
    /// transient doc-pointer block after that user span. `None` (default) keeps
    /// pre-kx behavior and avoids any embedder/API cost.
    pub kx_hints: Option<crate::context::kx_hints::KxHints>,
    /// mu-pcvqx: prompt-relevant memory injection. When `Some`, each turn
    /// the loop runs the last user message through `agent memory recall`,
    /// thresholds the scored hits, and anchors the survivors to that user
    /// span with the capability-hints dedup discipline — see
    /// [`crate::context::memory_hints`]. `None` (default) ⇒ off; wired by
    /// the daemon from `[recall].memory_hints`.
    pub memory_hints: Option<crate::context::memory_hints::MemoryHints>,
    /// mu-vcbm: the session's launch-time reasoning-effort default
    /// (`CreateSessionRequest.effort`). Seeds the loop's standing effort
    /// at session start; subsequent `/effort` changes ride in on
    /// `AgentInput::UserMessage` and override it. `None` ⇒ the provider's
    /// own construction-time default (its `--thinking` value, if any).
    pub effort: Option<Arc<str>>,
    /// mu-ucjhg: budget of consecutive tool rounds in which every call was
    /// refused by the retry/loop guard. Reaching it ends the ask with an
    /// error (see [`DEFAULT_MAX_GUARD_REFUSALS`]); `0` disables the floor.
    /// Wired from `[session].max_guard_refusals` at session creation.
    pub max_guard_refusals: u32,
    /// mu-048: this loop continues a session whose log already exists (a
    /// resume: the daemon's resume bootstrap). Explicit provenance, NOT
    /// inferred from `seed_messages` — a resume after a `/clear` starts
    /// with an empty history and is a continuation all the same.
    pub continuation: bool,
    /// mu-048: the session's spend meter, if a ceiling was armed (config
    /// `[spend]` or `mu ask --max-usd`). `None` — the default — meters
    /// nothing and stops nothing. A fresh session arms
    /// `SpendMeter::new(ceiling)`; a `continuation` MUST arm one restored
    /// from its log (`SpendMeter::from_projection`) — a fresh meter on a
    /// continuation is locked at loop start and every call refused, so a
    /// resumed session never gets a fresh allowance. Enforced here, at
    /// the model-call boundary, never by the model: see
    /// `Action::InvokeLlm`.
    pub spend_meter: Option<crate::spend::SpendMeter>,
    /// mu-048: where the ceiling's meter finds rate cards. `None` is the
    /// process-global catalog; a test passes a fixture so the faux provider
    /// can carry a card.
    pub rate_cards: Option<Arc<crate::model_catalog::ModelCatalogConfig>>,
    /// mu-049: the session's role, as its ranked roster — every rank the
    /// daemon could build, in rank order (`agent-role <role>`, the one
    /// roster, never a second list in config). The list is a CIRCULAR
    /// queue: when the route in force reports a usage cap
    /// (`Outcome::UsageLimit`) the session moves to the next rank after it,
    /// wrapping, skipping every route that has already capped; when none is
    /// left the cap ends the ask. A route in force that is not in the list
    /// starts the walk at rank 0. Empty (the default, no role) means a cap
    /// ends the turn as an error, as before.
    pub fallback_routes: Vec<FallbackRoute>,
    /// mu-049: the role the ranks came from, named in the error when every
    /// rank has capped. `None` for a list with no role behind it.
    pub fallback_role: Option<Arc<str>>,
    /// mu-049: the role's ranks the daemon could not build for an
    /// in-session switch (`provider/model`, e.g. a `claude-oauth` rank —
    /// `claude -p` from the dispatcher). Not in `fallback_routes`;
    /// named in the out-of-ranks error so it does not read as "out of
    /// tokens" for a model that simply cannot run here.
    pub fallback_unrunnable: Vec<Arc<str>>,
    /// mu-049: routes known to have capped before this loop started — a
    /// continuation passes `SessionEventLog::capped_routes()` from the
    /// predecessor's log, so a resume does not walk back onto them
    /// (invariant 1: the set is a projection of the log's durable
    /// `ProviderUsageLimit` records). A fresh session passes nothing.
    pub capped_routes: Vec<(Arc<str>, Arc<str>)>,
    /// mu-frvot: spend the last turn under [`AgentConfig::max_turns`] as
    /// an ANSWER turn — the rope gains a trailing `User` span carrying
    /// [`FINAL_ANSWER_PREAMBLE`], appended after the last tool result so it
    /// is the newest thing the model reads and the cached prefix ahead of
    /// it is untouched — so a model that reads first and answers last
    /// returns its answer instead of nothing when the cap trips. Tool
    /// definitions stay in the request: Anthropic rejects a request whose
    /// history holds `tool_use`/`tool_result` blocks but defines no tools,
    /// so the instruction, not the schema, is what withholds tools. The ask
    /// still ends as [`StopReason::IterationCap`]. Needs a cap of at least
    /// two: with one turn no budget was spent before it, so that turn runs
    /// unchanged. Wired from `[session].final_answer_turn`; `false` =
    /// pre-mu-frvot behaviour.
    pub final_answer_turn: bool,
    /// mu-051 P8b: what the dispatch gate does with a tool that needs
    /// approval, resolved by the daemon from the session's declared
    /// approver and `[session]` config.
    pub approval: ApprovalPolicy,
}

/// mu-051 P8b: how a session's approval prompts are settled when nobody
/// answers (spec §8). Resolved by the daemon at session creation from the
/// declared approver: `none` → [`Self::Refuse`], not declared →
/// [`Self::Bounded`], `interactive` → [`Self::Interactive`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalPolicy {
    /// No approver exists: refuse the call at once, raising no prompt.
    Refuse,
    /// Nobody said whether an approver exists: raise the prompt and deny
    /// it after `secs` (fail-closed), so a turn never parks forever.
    Bounded { secs: u64 },
    /// Someone is there: raise the prompt with an attention event and
    /// wait, or deny after `deny_after_secs` when the session set one.
    Interactive { deny_after_secs: Option<u64> },
}

/// mu-051 P8b: the default `[session] approval_timeout_secs`, the bound on
/// a prompt in a session that declared no approver.
pub const DEFAULT_APPROVAL_TIMEOUT_SECS: u64 = 180;

/// mu-049: builds a fallback route's provider — called AT THE SWITCH, so the
/// provider starts from the credentials current then (a Codex token the
/// active provider refreshed and rotated since session creation), not a
/// snapshot taken when the session was armed.
pub type RouteBuilder = Arc<dyn Fn() -> Result<Arc<dyn Provider>, String> + Send + Sync>;

/// mu-049: one fallback route — everything a `SwitchProvider` carries, so
/// applying it IS the mid-session switch `set_route` performs (limits,
/// output budget and usage semantics all follow the new model). The daemon
/// builds each route once at session creation (a route that cannot be
/// built is named there, not discovered at the cap) and `build` builds it
/// again, fresh, when the switch happens.
#[derive(Clone)]
pub struct FallbackRoute {
    pub build: RouteBuilder,
    pub provider_kind: Arc<str>,
    pub model: Arc<str>,
    /// `0` ⇒ no compaction headroom reservation (see `SwitchProvider`).
    pub max_output_tokens: usize,
    /// `0` ⇒ unset (see `SwitchProvider`).
    pub context_soft_limit: u64,
    /// `0` ⇒ unknown / no over-window preflight (see `SwitchProvider`).
    pub context_hard_limit: u64,
}

impl std::fmt::Debug for FallbackRoute {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FallbackRoute")
            .field("provider_kind", &self.provider_kind)
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}

/// mu-049: the soft limit a switch puts in force — the route's when known,
/// else what the compaction trigger falls back to (the spawn config, then
/// [`DEFAULT_COMPACTION_THRESHOLD`]), so a switch record never shows the
/// previous model's window as current.
fn effective_soft_limit(route_soft: u64, spawn_threshold: Option<usize>) -> u64 {
    if route_soft > 0 {
        route_soft
    } else {
        spawn_threshold.unwrap_or(DEFAULT_COMPACTION_THRESHOLD) as u64
    }
}

/// mu-049: the circular walk. The rank after `here` in `ranks` (wrapping to
/// rank 0; from rank 0 when `here` is not a rank) that is not `here` and has
/// not capped, or `None` when every rank has.
fn next_uncapped_route(
    ranks: &[FallbackRoute],
    here: &(Arc<str>, Arc<str>),
    capped: &[(Arc<str>, Arc<str>)],
) -> Option<FallbackRoute> {
    let key = |r: &FallbackRoute| (r.provider_kind.clone(), r.model.clone());
    let start = ranks
        .iter()
        .position(|r| key(r) == *here)
        .map_or(0, |i| i + 1);
    (0..ranks.len())
        .map(|step| &ranks[(start + step) % ranks.len()])
        .find(|r| key(r) != *here && !capped.contains(&key(r)))
        .cloned()
}

impl std::fmt::Debug for AgentConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentConfig")
            .field("max_turns", &self.max_turns)
            .field("system_prompt", &self.system_prompt.is_some())
            .field("compaction_threshold", &self.compaction_threshold)
            .field("project_context", &self.project_context.is_some())
            .field(
                "compaction_policy_override",
                &self.compaction_policy_override.is_some(),
            )
            .field("discover_hints", &self.discover_hints.is_some())
            .field("kx_hints", &self.kx_hints.is_some())
            .field("memory_hints", &self.memory_hints.is_some())
            .field("effort", &self.effort)
            .field("max_guard_refusals", &self.max_guard_refusals)
            .field("fallback_routes", &self.fallback_routes)
            .field("fallback_role", &self.fallback_role)
            .field("fallback_unrunnable", &self.fallback_unrunnable)
            .field("capped_routes", &self.capped_routes)
            .field("spend_meter", &self.spend_meter)
            .field("final_answer_turn", &self.final_answer_turn)
            .field("approval", &self.approval)
            .finish()
    }
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            max_turns: Some(20),
            system_prompt: None,
            compaction_threshold: None,
            max_output_tokens: 0,
            context_hard_limit: None,
            project_context: None,
            compaction_policy_override: None,
            seed_messages: Vec::new(),
            discover_hints: None,
            kx_hints: None,
            memory_hints: None,
            effort: None,
            max_guard_refusals: DEFAULT_MAX_GUARD_REFUSALS,
            continuation: false,
            spend_meter: None,
            rate_cards: None,
            fallback_routes: Vec::new(),
            fallback_role: None,
            fallback_unrunnable: Vec::new(),
            capped_routes: Vec::new(),
            final_answer_turn: true,
            approval: ApprovalPolicy::Bounded {
                secs: DEFAULT_APPROVAL_TIMEOUT_SECS,
            },
        }
    }
}

/// mu-frvot: what the model is told on the answer turn, as a trailing
/// `User` span in that one call's rope (see [`FINAL_ANSWER_SPAN_ID`]). A
/// rope span, not an `AgentMessage`: it is rebuilt per call and never
/// persists in the transcript or replays on resume. Not a `System` span:
/// Anthropic hoists every System span into the request's `system` field,
/// which heads the cache prefix, so changing it on the answer turn would
/// re-bill the whole conversation uncached exactly when the cap trips.
pub const FINAL_ANSWER_PREAMBLE: &str = "FINAL TURN: your tool budget for this request is spent. \
Do not call any tool on this turn. Answer now from what you already have, in the format the \
request asked for; if something is unverified, say so instead of looking it up.";

/// mu-frvot: span id of the answer-turn instruction, so tests and
/// forensics can find it in a rope or a projection.
pub const FINAL_ANSWER_SPAN_ID: &str = "final-answer-turn";

/// Provider-aware default for [`AgentConfig::max_turns`]. (mu-779s)
///
/// Empirically (2026-05-18 daemon `8c78230c467e1de7`) OpenAI models
/// dispatch noticeably more tool calls than Anthropic models on the
/// same prompt — 20 turns is enough for Anthropic but routinely caps
/// out OpenAI sessions on tool-heavy reads. Per-provider defaults keep
/// the ceiling honest without making operators pass `--max-iterations`
/// every time they touch a non-Anthropic provider.
///
/// `provider_kind` matches the strings produced by
/// [`ProviderSelector::provider_name`] (e.g. `"anthropic_api"`,
/// `"openai_codex"`). A config-defined provider reports its configured
/// name, which is not one of these — so it, like unknown / faux
/// providers, falls through to the conservative default.
///
/// [`ProviderSelector::provider_name`]: crate::protocol::ProviderSelector::provider_name
pub fn default_max_turns_for(provider_kind: &str) -> u32 {
    match provider_kind {
        "anthropic_api" | "anthropic_oauth" => 20,
        "openai_api" | "openai_codex" => 35,
        "openrouter" => 30,
        _ => 20,
    }
}

/// mu-lzkv6 clear-race fix: apply a context clear, PRESERVING any trailing
/// not-yet-answered user messages. An ask accepted just before the clear
/// has already appended its user message; wiping it sends the provider an
/// empty (or ragged) conversation — observed as a vllm 400 "Cannot apply
/// chat template to an empty conversation" when a clear raced two queued
/// asks. Semantics: history dies, pending questions survive and get
/// answered on the fresh context. The continuation projection applies the
/// same rule at the ContextCleared marker so live context and replay agree.
fn apply_context_clear(
    messages: &mut Vec<AgentMessage>,
    tool_history: &mut execute_tools::ToolHistory,
) {
    let tail_users = messages
        .iter()
        .rev()
        .take_while(|m| matches!(m, AgentMessage::User { .. }))
        .count();
    messages.drain(..messages.len() - tail_users);
    tool_history.clear();
}

#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Done(StopReason),
    IterationCap,
    Cancelled,
    Error(String),
    /// mu-049: the lane reported its subscription usage cap. Internal
    /// sentinel like `OutstandingCancelled`: the run loop switches the
    /// session to its next fallback route and re-issues the call, or —
    /// with none left, or when the capped call had already streamed
    /// output the client saw (`output_seen`: a re-issue would repeat it,
    /// the same hazard the retry policy's first-token guard prevents) —
    /// ends the ask exactly as an `Error` would. Never returned by
    /// `run()` itself.
    UsageLimit {
        limit: crate::agent::provider::UsageLimit,
        output_seen: bool,
        /// Whether the provider ACCEPTED the request before capping it
        /// (the in-stream form) or rejected it at request time (the 429
        /// body, a parsed error response). Under a spend ceiling
        /// (mu-048) an accepted request that returned no usage is unknown
        /// money and locks the meter; a rejection is not a bill.
        accepted: bool,
    },
    /// mu-035 Phase C narrow-cancel: the current ask was aborted via
    /// `AgentInput::CancelOutstanding`, but the SESSION is still
    /// alive. The outer run() loop catches this from the inner
    /// handlers, emits a Done(Aborted) event for the ask, resets
    /// per-ask state, and continues to wait for the next ask. Not
    /// returned by run() itself — purely an internal sentinel.
    OutstandingCancelled {
        reason: String,
    },
}

/// Internal action queue. Callers push `AgentInput` via `AgentLoop::send`;
/// the run function wraps `AgentInput::UserMessage` as
/// `Action::External(...)` and pushes it to the queue. Internal state
/// transitions (`InvokeLlm`, `ExecuteTools`, `MaybeFinish`) are private.
#[derive(Debug)]
enum Action {
    External(AgentInput),
    /// mu-roz1e: inject a turn-boundary driver input (operator UserMessage,
    /// watch completion, dialogue message, or mailbox message) into the
    /// current ask's context (push the message + emit `Interjected`) instead
    /// of deferring it to a fresh ask. The queued `InvokeLlm` that follows
    /// then runs the model with the input in context. The `arrival_unix_ms`
    /// is captured at PLANNING time (when the planner runs, after the
    /// tool/stream completes), not at the true arrival/buffering time — the
    /// wrapper conveys that the input predates work done since, but the skew
    /// equals the remaining tool/stream duration.
    Interject(AgentInput, u64),
    InvokeLlm,
    ExecuteTools(Vec<ToolCall>),
    MaybeFinish,
    StartAutonomousIteration {
        iteration: u32,
        motivation: String,
        inject_message: bool,
    },
}

// ============================================================================
// Pure planners
// ============================================================================
//
// Logic between queue-mediated steps gets extracted as pure functions
// here. The async I/O parts of the loop call these to decide what to
// queue / emit, then perform the side effects themselves.
//
// Tests can target the planners directly without async machinery — the
// queue-flow integration is covered by the existing behavior tests
// (B-1..B-7) using mock providers and tools.

/// How many consecutive actionless turns the loop will auto-continue
/// through before giving up and ending the ask. Bounds a provider stuck
/// emitting empties so it can't spin forever (also backstopped by the
/// `max_turns` iteration cap, which every re-invoke counts against).
/// (mu-rb4u)
const MAX_EMPTY_TURN_RETRIES: u32 = 3;

/// mu-ucjhg: default for [`AgentConfig::max_guard_refusals`] — consecutive
/// tool rounds consisting solely of retry/loop-guard refusals before the
/// loop ends the ask. The guards bound the tool call, not the turn: each
/// refusal is an ordinary error tool result and so a full model round
/// trip, and a model that answers every refusal with the same call runs
/// until an external cap (observed 2026-09-03: one byte-identical bash
/// call refused 205 times — 5 loop guard, 200 retry guard — up to the
/// driver's 1200 s wall timeout at 250 requests). This bounds the turn.
pub const DEFAULT_MAX_GUARD_REFUSALS: u32 = 5;

/// A turn is "actionless" when the model returned neither a tool call nor
/// any visible text — e.g. an OpenAI Responses-API reasoning-only
/// completion (`content: []`, `stop_reason: end_turn`, no usage). Such a
/// turn carries no answer and no action; routing it straight to
/// `MaybeFinish` ends the ask and forces the operator to type "continue".
/// The loop auto-continues on it instead (bounded). (mu-rb4u)
fn is_actionless_turn(msg: &AssistantMessage) -> bool {
    msg.content.iter().all(|block| match block {
        ContentBlock::ToolCall(_) => false,
        ContentBlock::Text { text } => text.trim().is_empty(),
        // Reasoning-only output is not, on its own, an actionable turn.
        ContentBlock::Thinking { .. } => true,
    })
}

/// Output of `plan_post_invoke_llm`.
struct PostInvokeLlmPlan {
    /// True iff the loop should emit `AgentEvent::TurnEnd` before
    /// pushing actions. False when tool calls are queued — TurnEnd
    /// then gets emitted by `plan_post_execute_tools` after tools
    /// complete.
    emit_turn_end: bool,
    /// Actions to push to the back of the queue, in order.
    actions: Vec<Action>,
}

/// Decide what to do after the assistant message comes back from a
/// successful `InvokeLlm`. Pure — given the assistant message and any
/// `UserMessage`s that were buffered during the LLM stream, produces
/// the actions to enqueue and whether to emit TurnEnd.
fn plan_post_invoke_llm(
    assistant_msg: &AssistantMessage,
    buffered: Vec<AgentInput>,
    arrival_unix_ms: u64,
) -> PostInvokeLlmPlan {
    let tool_calls: Vec<ToolCall> = assistant_msg
        .content
        .iter()
        .filter_map(|c| match c {
            ContentBlock::ToolCall(tc) => Some(tc.clone()),
            _ => None,
        })
        .collect();

    let mut actions = Vec::new();

    if tool_calls.is_empty() {
        // No tool calls — the ask's turn-chain is complete. TurnEnd
        // here, then ALWAYS MaybeFinish FIRST: the per-ask `Done`
        // terminus is emitted there, and it must land before any
        // buffered UserMessage starts the next ask. (mu-wf5w: the old
        // shape skipped MaybeFinish entirely when buffered UMs
        // existed — "the loop continues naturally" — so the completed
        // ask never emitted `done`. Verified consequence in session
        // 1a7812f064510d91: the client's live block never committed
        // and the whole turn vanished from scrollback. The skip also
        // leaked started_at / turn_count / aggregated_usage into the
        // next ask, inflating its Done and marching turn_count toward
        // IterationCap across asks.)
        actions.push(Action::MaybeFinish);
        for input in buffered {
            actions.push(Action::External(input));
        }
        PostInvokeLlmPlan {
            emit_turn_end: true,
            actions,
        }
    } else {
        // Tool calls — defer TurnEnd until after ExecuteTools.
        actions.push(Action::ExecuteTools(tool_calls));
        // mu-roz1e: a driver input (operator interjection / watch / dialogue /
        // mailbox) buffered DURING the provider stream is injected into the
        // current ask's context (Interject) so the model sees it on the next
        // iteration — the same mid-turn path as a tool-boundary interjection.
        // Non-driver inputs (StartAutonomous / ScheduleWakeup) keep their
        // baseline External position.
        // The timestamp is captured at PLANNING time (when the planner runs,
        // after the provider stream completes), not at the true arrival/
        // buffering time. The wrapper still conveys that the message predates
        // work done since, but the skew equals the remaining stream duration.
        for input in buffered {
            if matches!(
                input,
                AgentInput::UserMessage(..)
                    | AgentInput::WatchCompleted { .. }
                    | AgentInput::DialogueMessage { .. }
                    | AgentInput::MailboxMessage { .. }
            ) {
                actions.push(Action::Interject(input, arrival_unix_ms));
            } else {
                actions.push(Action::External(input));
            }
        }
        PostInvokeLlmPlan {
            emit_turn_end: false,
            actions,
        }
    }
}

/// Decide what to enqueue after `ExecuteTools` completes. Pure.
/// Buffered inputs keep their baseline FIFO position before the next
/// `InvokeLlm`; `StartAutonomous` itself defers when that continuation is
/// already queued, so it cannot interpose an autonomous model turn between an
/// assistant tool call and its tool results.
///
/// mu-roz1e: a buffered driver input (UserMessage, WatchCompleted,
/// DialogueMessage, MailboxMessage) that arrived DURING an active response
/// (at a turn boundary or during the provider stream) is injected into the
/// current ask's context (Interject) instead of deferred to a fresh ask —
/// the operator steers mid-flight without the agent having already gone down
/// the wrong path. Non-driver inputs (StartAutonomous, ScheduleWakeup) keep
/// their baseline External position.
///
/// mu-spk7: when EVERY executed call was an ends-turn tool (watch) and
/// succeeded, the ask completes here — `MaybeFinish` first (the per-ask
/// `Done` terminus, same ordering rationale as the text-only path in
/// `plan_post_invoke_llm` / mu-wf5w), then any buffered inputs start the
/// next ask. Re-invoking instead handed the model its own "Watch
/// registered — end your turn" result and demanded a response; weak
/// models answered by re-issuing the identical call.
fn plan_post_execute_tools(
    buffered: Vec<AgentInput>,
    all_ends_turn: bool,
    arrival_unix_ms: u64,
) -> Vec<Action> {
    let mut actions = Vec::with_capacity(buffered.len() + 1);
    if all_ends_turn {
        actions.push(Action::MaybeFinish);
        for input in buffered {
            actions.push(Action::External(input));
        }
        return actions;
    }
    // mu-roz1e: the timestamp is captured at PLANNING time (when the planner
    // runs, after the tool/stream completes), not at the true arrival/buffering
    // time. The wrapper still conveys that the message predates work done
    // since (the planner runs after the work), but the skew equals the
    // remaining tool-call duration. Stamping at the buffering site
    // (execute_tools.rs / invoke.rs) would require changing the `buffered`
    // type to carry per-input arrival times — a follow-up refactor.
    for input in buffered {
        // mu-roz1e: a driver input (operator interjection / watch / dialogue /
        // mailbox) is injected into the current ask's context (Interject)
        // rather than deferred to a fresh ask. Non-driver inputs
        // (StartAutonomous / ScheduleWakeup) keep their baseline External
        // position.
        if matches!(
            input,
            AgentInput::UserMessage(..)
                | AgentInput::WatchCompleted { .. }
                | AgentInput::DialogueMessage { .. }
                | AgentInput::MailboxMessage { .. }
        ) {
            actions.push(Action::Interject(input, arrival_unix_ms));
        } else {
            actions.push(Action::External(input));
        }
    }
    actions.push(Action::InvokeLlm);
    actions
}

/// mu-htbz0 (panel finding): driver inputs already PLANNED into the queue —
/// `External` or `Interject` actions from an earlier buffering round of this
/// ask — must survive an abort the same way the aborting stage's own drained
/// vec does. (Concrete loss without this: a message buffered during the
/// stream is queued as `Interject`; the cancel lands during the NEXT stage's
/// tool run; that stage's buffered vec is empty and `queue.clear()` destroys
/// the queued `Interject` — message and mu-046 ticket both gone.)
///
/// Drains the queue, returning every queued INPUT (`External` payloads of
/// any kind — driver and lifecycle alike, matching what the abort arms
/// requeue from the stages' buffered vecs — plus `Interject` payloads) in
/// queue order. Turn-chain actions (`InvokeLlm` / `ExecuteTools` /
/// `MaybeFinish` / `StartAutonomousIteration`) belong to the aborted ask and
/// are dropped, exactly as the bare `queue.clear()` did before. `Interject`
/// demotes to a fresh-ask input: the ask it was going to interject into no
/// longer exists.
fn salvage_queued_driver_inputs(queue: &mut VecDeque<Action>) -> Vec<AgentInput> {
    let mut salvaged = Vec::new();
    for action in queue.drain(..) {
        match action {
            Action::External(input) => salvaged.push(input),
            Action::Interject(input, _) => salvaged.push(input),
            _ => {}
        }
    }
    salvaged
}

/// Pure dedup check: should we push `InvokeLlm` after processing a
/// UserMessage? Yes unless one is already queued (back-to-back UMs
/// share one LLM call).
fn should_push_invoke_llm(queue: &VecDeque<Action>) -> bool {
    !queue.iter().any(|a| matches!(a, Action::InvokeLlm))
}

fn has_queued_turn_chain_action(queue: &VecDeque<Action>) -> bool {
    queue.iter().any(|a| {
        matches!(
            a,
            Action::InvokeLlm
                | Action::ExecuteTools(_)
                | Action::MaybeFinish
                | Action::StartAutonomousIteration { .. }
        )
    })
}

fn queued_external_drives_model(queue: &VecDeque<Action>) -> bool {
    queue.iter().any(|a| {
        matches!(
            a,
            Action::External(
                AgentInput::UserMessage(..)
                    | AgentInput::WatchCompleted { .. }
                    | AgentInput::DialogueMessage { .. }
                    | AgentInput::MailboxMessage { .. }
            )
        )
    })
}

fn queued_schedule_wakeup(queue: &VecDeque<Action>) -> bool {
    queue
        .iter()
        .any(|a| matches!(a, Action::External(AgentInput::ScheduleWakeup { .. })))
}

async fn terminate_autonomous_error_if_active(
    events: &mpsc::Sender<AgentEvent>,
    mode: &mut RunMode,
    message: String,
) {
    let iteration = match mode {
        RunMode::Autonomous { iteration, .. } => *iteration,
        _ => return,
    };
    let _ = events
        .send(AgentEvent::AutonomousIterationCompleted {
            iteration,
            outcome: AutonomousIterationOutcome::IterationError {
                message: message.clone(),
            },
        })
        .await;
    let _ = events
        .send(AgentEvent::AutonomousTerminated {
            reason: AutonomousTerminationReason::Errored { message },
        })
        .await;
    *mode = RunMode::Idle;
}

/// Handle to a running agent loop.
#[derive(Debug)]
pub struct AgentLoop {
    tx: mpsc::Sender<AgentInput>,
    handle: JoinHandle<Outcome>,
}

/// Inputs to construct an agent loop, bundled so [`AgentLoop::spawn`] and the
/// internal `run` task take one argument instead of nine. Built by the caller
/// (the daemon's session manager) and consumed on spawn.
pub struct SpawnArgs {
    pub provider: Arc<dyn Provider>,
    pub provider_kind: Arc<str>,
    pub model: Arc<str>,
    pub tools: Vec<Arc<dyn Tool>>,
    pub config: AgentConfig,
    pub events: mpsc::Sender<AgentEvent>,
    pub pending_approvals: PendingApprovals,
    pub capability: SessionCapability,
    /// mu-context-limits-wire phase 2: the LIVE context soft limit (=
    /// compaction trigger) in tokens, shared with the daemon so
    /// `session.set_config` can change it mid-session. The loop reads it
    /// at each compaction check; `0` means "unset — fall back to
    /// `config.compaction_threshold`, then `DEFAULT_COMPACTION_THRESHOLD`".
    /// A shared atomic (not an `AgentInput`) so a set during streaming or
    /// a tool call isn't intercepted/lost by the mid-turn input drains.
    pub live_context_soft_limit: Arc<AtomicU64>,
}

impl std::fmt::Debug for SpawnArgs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // `provider`/`tools` are trait objects without Debug; show the
        // identifying, printable fields and elide the rest.
        f.debug_struct("SpawnArgs")
            .field("provider_kind", &self.provider_kind)
            .field("model", &self.model)
            .field("tools", &self.tools.len())
            .finish_non_exhaustive()
    }
}

impl AgentLoop {
    /// Spawn a new agent loop on the current tokio runtime.
    ///
    /// `SpawnArgs::pending_approvals` is the shared registry the loop uses when
    /// dispatching tools with `PermissionLevel::Ask`: it inserts a
    /// fresh oneshot under a generated `request_id`, emits
    /// `AgentEvent::InputRequired`, then awaits the oneshot. The
    /// daemon's dispatch handler for `session.respond_to_input_required`
    /// is responsible for taking the oneshot out and sending the
    /// decision.
    pub fn spawn(args: SpawnArgs) -> Self {
        let (tx, rx) = mpsc::channel(32);
        let handle = tokio::spawn(run(args, rx));
        Self { tx, handle }
    }

    /// Push input. Returns `Err` with the input if the loop has terminated.
    // result_large_err: returning the rejected input by value IS the API —
    // mpsc::Sender::send semantics, so a caller can retry or log what was
    // dropped. Boxing it would churn every caller to save a stack copy on
    // the error path only.
    #[allow(clippy::result_large_err)]
    pub async fn send(&self, input: AgentInput) -> Result<(), AgentInput> {
        self.tx.send(input).await.map_err(|e| e.0)
    }

    /// Clone the input sender. Used by the daemon's session manager
    /// to drive the loop without holding the AgentLoop value, so
    /// sync-locked map lookups can clone-and-drop the lock before
    /// awaiting on the send.
    pub fn sender(&self) -> mpsc::Sender<AgentInput> {
        self.tx.clone()
    }

    /// Wait for the loop to finish.
    ///
    /// As of mu-035 Phase A (multi-turn fix), the agent loop no
    /// longer terminates after one ask. It runs until its input
    /// channel closes (all senders dropped) or it receives Cancel.
    /// `join` therefore drops the owned `tx` BEFORE awaiting the
    /// handle, so the loop sees its sole sender close and exits
    /// cleanly. If the daemon's session manager holds a cloned
    /// sender (via `sender()`), the loop will wait for that to
    /// also drop — which is what we want: the session is alive as
    /// long as the daemon has a way to talk to it.
    pub async fn join(self) -> Outcome {
        let Self { tx, handle } = self;
        drop(tx); // close the owned input sender so the loop can exit
        handle
            .await
            .unwrap_or_else(|_| Outcome::Error("loop task panicked".into()))
    }
}

/// Outer loop entry: delegates to [`run_inner`] and then closes out
/// any receipt tickets still pending when the loop terminates without
/// a Done (spec mu-046 WP4, INV-4: every `CommandReceived` should gain
/// exactly one receipt). The main case is `cancel_session` /
/// channel-close mid-ask: `run_inner` returns `Outcome::Cancelled`
/// without emitting a Done, so we emit a synthetic terminal
/// `Done(Aborted)` (or `Done(Error)` for error outcomes) carrying the
/// pending tickets — the forwarder turns each into a `CommandFailed`
/// receipt. Loops with no pending tickets (every pre-mu-046 flow and
/// all direct loop tests) see no behavior change. Asks still queued
/// but never started when the loop dies remain orphans — the legible
/// crash marker INV-4 allows.
async fn run(args: SpawnArgs, input_rx: mpsc::Receiver<AgentInput>) -> Outcome {
    let events = args.events.clone();
    let mut pending_tickets: Vec<CommandTicket> = Vec::new();
    let outcome = run_inner(args, input_rx, &mut pending_tickets).await;
    if !pending_tickets.is_empty() {
        let stop_reason = match &outcome {
            Outcome::Error(_) => StopReason::Error,
            _ => StopReason::Aborted,
        };
        let _ = events
            .send(AgentEvent::Done {
                stop_reason,
                turn_count: 0,
                usage: None,
                elapsed_ms: None,
                command_receipts: std::mem::take(&mut pending_tickets),
            })
            .await;
    }
    outcome
}

async fn run_inner(
    args: SpawnArgs,
    mut input_rx: mpsc::Receiver<AgentInput>,
    pending_tickets: &mut Vec<CommandTicket>,
) -> Outcome {
    let SpawnArgs {
        provider,
        provider_kind,
        model,
        tools,
        config,
        events,
        pending_approvals,
        capability,
        live_context_soft_limit,
    } = args;
    let mut provider = provider;
    let mut current_provider_kind = provider_kind;
    let mut current_model = model;
    // mu-048: the spend meter, when a ceiling is armed. Fed after every
    // assistant message with usage, asked before every model call. The
    // catalog it prices with is resolved only then: a loop with no ceiling
    // (the default) never loads it — the first `global()` call parses the
    // catalog files, and a loop that pays that on startup arrives at its
    // first tool call late enough to break an interjection test's timing.
    // mu-048: session-lived — a ClearContext empties the context and refunds
    // nothing, so the meter is deliberately not reset by any clear path. A
    // continuation that arrived with a FRESH meter is locked here: its
    // spend is in its log, and a caller that did not restore it does not
    // get to grant a fresh allowance.
    let mut spend_meter = config.spend_meter.clone();
    if let Some(meter) = spend_meter.as_mut() {
        if config.continuation && !meter.restored() {
            tracing::warn!(
                "spend ceiling armed on a continued session without its spend history; locking"
            );
            meter.lock_unrestored();
        }
    }
    let rate_cards: Option<&crate::model_catalog::ModelCatalogConfig> =
        spend_meter
            .as_ref()
            .map(|_| match config.rate_cards.as_deref() {
                Some(c) => c,
                None => crate::model_catalog::global(),
            });
    // mu-ub6q: the compaction-trigger output reservation for the model
    // currently in force. Seeded from the creation-time config and
    // updated on every `SwitchProvider` so a mid-session model switch
    // re-reserves the new model's output budget. The switch handler
    // updates its companion (the `live_context_soft_limit` atomic) in the
    // same step, so the two halves of the effective trigger never diverge.
    let mut current_max_output_tokens = config.max_output_tokens;
    // mu-w8ap: hard model window for pre-dispatch refusal on silent-
    // truncating providers (ollama). Updated alongside the soft limit and
    // output reservation on provider switches.
    let mut current_context_hard_limit = config.context_hard_limit;
    // mu-vcbm: the session's standing reasoning effort. Seeded from the
    // launch-time default, then updated stickily whenever a UserMessage
    // arrives carrying a `/effort` change. Passed to `Provider::stream`
    // each turn; `None` ⇒ the provider's own construction-time default.
    let mut current_effort: Option<Arc<str>> = config.effort.clone();
    // mu-mh4: a resumed (forked) session starts mid-conversation, seeded
    // with the continuation projection of its predecessor's log; a fresh
    // session starts empty (the default — seed_messages is `Vec::new()`).
    let mut messages: Vec<AgentMessage> = config.seed_messages.clone();
    // mu-lzkv6 clear-leak fix: context epoch. A ClearContext bumps it;
    // compaction state (the baseline rope and any in-flight background
    // compaction) belongs to the epoch it was captured in and must never
    // survive into the next — the baseline holds the full pre-clear
    // conversation, so installing or reusing it after a clear silently
    // resurrects the cleared context (observed: /clear on a resumed
    // session kept sending the poisoned 138k rope while the message vec
    // said 1).
    let mut context_epoch: u64 = 0;
    let mut bg_compaction_epoch: u64 = 0;
    let mut queue: VecDeque<Action> = VecDeque::new();
    let mut turn_count: u32 = 0;
    // mu-rb4u: consecutive actionless (empty / reasoning-only) turns since
    // the last turn that produced a tool call or visible text. Reset at
    // ask start and on any non-actionless turn; bounds the empty-turn
    // auto-continue at `MAX_EMPTY_TURN_RETRIES`.
    let mut consecutive_empty_turns: u32 = 0;
    // mu-049: the role's ranks (a route named twice is one route: the
    // first mention wins), the routes that have capped so far, and the
    // driver inputs a capped call drained off the channel — carried into
    // the re-issued call so the retry sees them exactly as the original
    // would have.
    let mut fallback_routes: Vec<FallbackRoute> = Vec::new();
    for r in &config.fallback_routes {
        if !fallback_routes
            .iter()
            .any(|q| q.provider_kind == r.provider_kind && q.model == r.model)
        {
            fallback_routes.push(r.clone());
        }
    }
    let mut capped_routes: Vec<(Arc<str>, Arc<str>)> = config.capped_routes.clone();
    let mut carried_buffered: Vec<AgentInput> = Vec::new();
    // mu-ucjhg: consecutive tool rounds in which every call was refused by
    // the retry/loop guard. Reset at ask start and on any round with a call
    // the guards let through; ends the ask at `config.max_guard_refusals`.
    let mut consecutive_guard_refused_rounds: u32 = 0;
    let mut mode: RunMode = RunMode::Idle;
    let mut aggregated_usage: Option<Usage> = None;
    let mut last_stop_reason: Option<StopReason> = None;
    let mut started_at: Option<Instant> = None;
    let mut tool_history = ToolHistory::default();
    let mut model_call_id: u32 = 0;

    let session_started_at = Instant::now();

    let mut bg_compaction =
        crate::context::BackgroundCompactionState::new(crate::context::CompactionQuota::default());
    let mut compaction_baseline: Option<CompactionBaseline> = None;
    // mu-0x5i: every capability hint injected in this session, each
    // anchored to the user message it was ranked for. This is the whole
    // dedup + cache story — see `context::capability_hints`:
    //   * a hint stays at its anchor, so the prefix through it is
    //     byte-stable for the rest of the session;
    //   * a capability named by any LIVE record is never named again;
    //   * a record whose anchor compaction dropped is pruned, which
    //     re-arms its capabilities (they left the context, so
    //     "already in context" stopped being true).
    // Records with `text: None` memoize "this turn ranked to nothing",
    // so tool rounds don't re-rank (or re-embed) the same intent.
    let mut capability_hints: Vec<crate::context::capability_hints::InjectedHint> = Vec::new();
    // Prompt-time kx recall is also memoized once per ask/autonomous
    // iteration so tool rounds don't re-run the embedder or mutate the
    // provider prompt.
    let mut kx_hint_memo: Option<(String, Option<String>)> = None;
    // mu-pcvqx: prompt-relevant memory hints, anchored + deduped exactly
    // like capability hints (a memory named by a live record is never
    // re-injected; a record whose anchor compaction dropped is pruned and
    // re-arms its memories). `text: None` memoizes "ranked to nothing" so
    // tool rounds don't re-run the embedder.
    let mut memory_hints: Vec<crate::context::memory_hints::InjectedMemoryHint> = Vec::new();
    // mu-wsgx: feedback anchor for the compaction-trigger measure.
    // None until the first provider-reported usage; reset on provider
    // switch (different tokenizer + accounting convention).
    let mut feedback_anchor: Option<FeedbackAnchor> = None;

    let _ = events.send(AgentEvent::AgentStart).await;

    loop {
        while let Ok(input) = input_rx.try_recv() {
            match input {
                AgentInput::Cancel => return Outcome::Cancelled,
                AgentInput::CancelOutstanding { .. } => {}
                AgentInput::ClearContext { reason } => {
                    // mu-lzkv6: in-place context reset. History and tool
                    // memory drop; session/WAL/grants/system prompt stay
                    // (prompt + schemas are assembled per-request).
                    // Trailing unanswered user messages survive (clear-race
                    // fix — see apply_context_clear).
                    apply_context_clear(&mut messages, &mut tool_history);
                    compaction_baseline = None;
                    feedback_anchor = None;
                    context_epoch += 1;
                    let _ = events.send(AgentEvent::ContextCleared { reason }).await;
                }
                AgentInput::SwitchProvider {
                    provider: new,
                    provider_kind: new_kind,
                    model: new_model,
                    max_output_tokens: new_max_output,
                    context_soft_limit: new_soft,
                    context_hard_limit: new_hard,
                } => {
                    let old_kind: Arc<str> = Arc::from(current_provider_kind.as_ref());
                    let old_model: Arc<str> = Arc::from(current_model.as_ref());
                    provider = new;
                    current_provider_kind = new_kind.clone();
                    current_model = new_model.clone();
                    current_max_output_tokens = new_max_output;
                    current_context_hard_limit = nonzero_usize(new_hard);
                    // mu-ub6q: store the new soft limit in the SAME handler
                    // that sets the reservation, so the effective trigger
                    // never pairs a new reservation with the old soft limit.
                    live_context_soft_limit.store(new_soft, Ordering::Relaxed);
                    // mu-wsgx: the old provider's actuals don't
                    // transfer (different tokenizer + accounting).
                    feedback_anchor = None;
                    let _ = events
                        .send(AgentEvent::ProviderSwitched {
                            old_provider_kind: old_kind,
                            old_model,
                            new_provider_kind: new_kind,
                            new_model,
                            // mu-rf9x: re-register the accounting
                            // convention for the provider now in force.
                            usage_semantics: provider.capabilities().usage_semantics,
                            // mu-049: the limits now in force, so the durable log (and
                            // its status projections) follows every switch, not only
                            // `set_route` — a fallback switch made here included
                            max_output_tokens: new_max_output,
                            // the soft limit IN FORCE: the route's, or — unknown —
                            // what the compaction trigger falls back to
                            context_soft_limit: effective_soft_limit(
                                new_soft,
                                config.compaction_threshold,
                            ),
                            context_hard_limit: new_hard,
                        })
                        .await;
                }
                AgentInput::UserMessage(..)
                | AgentInput::StartAutonomous { .. }
                | AgentInput::ScheduleWakeup { .. }
                | AgentInput::WatchCompleted { .. }
                | AgentInput::DialogueMessage { .. }
                | AgentInput::MailboxMessage { .. } => {
                    queue.push_back(Action::External(input));
                }
            }
        }

        let action = if let Some(a) = queue.pop_front() {
            a
        } else {
            match input_rx.recv().await {
                Some(AgentInput::Cancel) => return Outcome::Cancelled,
                Some(AgentInput::CancelOutstanding { .. }) => {
                    continue;
                }
                Some(AgentInput::SwitchProvider {
                    provider: new,
                    provider_kind: new_kind,
                    model: new_model,
                    max_output_tokens: new_max_output,
                    context_soft_limit: new_soft,
                    context_hard_limit: new_hard,
                }) => {
                    let old_kind: Arc<str> = Arc::from(current_provider_kind.as_ref());
                    let old_model: Arc<str> = Arc::from(current_model.as_ref());
                    provider = new;
                    current_provider_kind = new_kind.clone();
                    current_model = new_model.clone();
                    current_max_output_tokens = new_max_output;
                    current_context_hard_limit = nonzero_usize(new_hard);
                    // mu-ub6q: store the new soft limit in the SAME handler
                    // that sets the reservation, so the effective trigger
                    // never pairs a new reservation with the old soft limit.
                    live_context_soft_limit.store(new_soft, Ordering::Relaxed);
                    // mu-wsgx: the old provider's actuals don't
                    // transfer (different tokenizer + accounting).
                    feedback_anchor = None;
                    let _ = events
                        .send(AgentEvent::ProviderSwitched {
                            old_provider_kind: old_kind,
                            old_model,
                            new_provider_kind: new_kind,
                            new_model,
                            // mu-rf9x: re-register the accounting
                            // convention for the provider now in force.
                            usage_semantics: provider.capabilities().usage_semantics,
                            // mu-049: the limits now in force, so the durable log (and
                            // its status projections) follows every switch, not only
                            // `set_route` — a fallback switch made here included
                            max_output_tokens: new_max_output,
                            // the soft limit IN FORCE: the route's, or — unknown —
                            // what the compaction trigger falls back to
                            context_soft_limit: effective_soft_limit(
                                new_soft,
                                config.compaction_threshold,
                            ),
                            context_hard_limit: new_hard,
                        })
                        .await;
                    continue;
                }
                Some(input) => Action::External(input),
                None => break,
            }
        };

        match action {
            Action::StartAutonomousIteration {
                iteration,
                motivation,
                inject_message,
            } => {
                let _ = events
                    .send(AgentEvent::AutonomousIterationStarted {
                        iteration,
                        motivation: motivation.clone(),
                    })
                    .await;
                if inject_message {
                    let msg = AgentMessage::User {
                        content: motivation,
                    };
                    let _ = events
                        .send(AgentEvent::MessageStart {
                            message: msg.clone(),
                        })
                        .await;
                    messages.push(msg.clone());
                    let _ = events.send(AgentEvent::MessageEnd { message: msg }).await;
                }
                if should_push_invoke_llm(&queue) {
                    queue.push_back(Action::InvokeLlm);
                }
            }
            Action::Interject(input, arrival_unix_ms) => {
                // mu-roz1e: a turn-boundary interjection — inject the message
                // into the current ask's context (so the model sees it on the
                // next iteration) instead of starting a fresh ask. The queued
                // `InvokeLlm` that follows runs the model with it in context.
                // Per-ask state (turn_count / started_at / aggregated_usage)
                // is deliberately NOT reset: the interjection is part of THIS
                // ask, not a new one.
                //
                // mu-roz1e (panel finding): if the queue already has a
                // `MaybeFinish` (pushed by `plan_post_execute_tools` when
                // `all_ends_turn` is true), there is no continuation to
                // inject into — the ask is ending. Defer the interjection to
                // a fresh ask (External) instead of injecting it into a
                // context that will never be run. Use push_back so the
                // deferred input is processed AFTER the current ask's Done
                // terminus (the interjection is for the NEXT ask, not the
                // current one).
                if queue.iter().any(|a| matches!(a, Action::MaybeFinish)) {
                    queue.push_back(Action::External(input));
                    continue;
                }
                // mu-roz1e (panel finding): only UserMessage is an operator
                // interjection. WatchCompleted/DialogueMessage/MailboxMessage
                // are NOT operator steering — the wrapper must not mislabel
                // them as "operator interjection ... correction to the current
                // trajectory". The notification text already identifies the
                // source ([Watch], [Dialogue], [Mailbox]).
                let is_user_message = matches!(input, AgentInput::UserMessage(..));
                let (msg, ticket, effort) = match input {
                    AgentInput::UserMessage(msg, ticket, effort) => (msg, ticket, effort),
                    // mu-roz1e (panel finding): use the SAME notification
                    // formats as the External handlers — the Interject path
                    // must not drop the load-bearing retrieval instructions
                    // (mailbox mu-07g0), the watch "Act on this result" nudge,
                    // or the dialogue reply guidance.
                    AgentInput::WatchCompleted { note, summary } => (
                        AgentMessage::User {
                            content: format!(
                                "[Watch] '{note}' finished.\n{summary}\n\nAct on this result."
                            ),
                        },
                        None,
                        None,
                    ),
                    AgentInput::DialogueMessage { from, content } => (
                        AgentMessage::User {
                            content: format!(
                                "[Dialogue] {from}: {content}\n\n\
                                 You may reply with dialogue_say if appropriate."
                            ),
                        },
                        None,
                        None,
                    ),
                    AgentInput::MailboxMessage {
                        from_session_id,
                        message_kind,
                        subject,
                        seq,
                    } => (
                        AgentMessage::User {
                            content: format!(
                                "[Mailbox] New {message_kind} message (seq {seq}) from \
                                 {from_session_id}: {subject}\n\
                                 Stored durably in your mailbox. To read the full \
                                 message: mailbox tool, action=read, seq={seq}."
                            ),
                        },
                        None,
                        None,
                    ),
                    // StartAutonomous / ScheduleWakeup are lifecycle inputs,
                    // not context injections — defer them to a fresh ask.
                    _ => {
                        queue.push_back(Action::External(input));
                        continue;
                    }
                };
                if let Some(t) = ticket {
                    pending_tickets.push(*t);
                }
                if let Some(e) = effort {
                    current_effort = Some(e);
                }
                // mu-roz1e: wrap the interjection so the model can tell it
                // arrived MID-TURN (during an active response) rather than as
                // a fresh ask. The timestamp is captured at PLANNING time
                // (after the tool/stream completes), not at the true arrival/
                // buffering time — the wrapper conveys that the message
                // predates work done since, but the skew equals the remaining
                // tool/stream duration. Rendered as readable UTC.
                //
                // mu-roz1e (panel finding): only UserMessage is an operator
                // interjection. WatchCompleted/DialogueMessage/MailboxMessage
                // are NOT operator steering — the "operator interjection ...
                // correction to the current trajectory" framing is semantically
                // wrong for a watch completion (an autonomous result the agent
                // asked for) or a peer's dialogue/mailbox message. Those get a
                // simpler mid-turn marker without the operator-attribution.
                let arrived_at_utc = {
                    let secs = arrival_unix_ms / 1000;
                    // Render as UTC ISO 8601 (YYYY-MM-DDTHH:MM:SSZ).
                    // This is a simple civil-from-days conversion (no
                    // external crate needed).
                    let days = (secs / 86400) as i64;
                    let secs_of_day = secs % 86400;
                    let hh = secs_of_day / 3600;
                    let mm = (secs_of_day % 3600) / 60;
                    let ss = secs_of_day % 60;
                    // Civil from days (Howard Hinnant's algorithm).
                    let z = days + 719468;
                    let era = z / 146097;
                    let doe = z - era * 146097;
                    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
                    let y = yoe + era * 400;
                    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
                    let mp = (5 * doy + 2) / 153;
                    let d = doy - (153 * mp + 2) / 5 + 1;
                    let m = if mp < 10 { mp + 3 } else { mp - 9 };
                    let y = if m <= 2 { y + 1 } else { y };
                    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z", y, m, d, hh, mm, ss)
                };
                let inner_content = match &msg {
                    AgentMessage::User { content } => content.clone(),
                    AgentMessage::Assistant(am) => am
                        .content
                        .iter()
                        .filter_map(|b| match b {
                            ContentBlock::Text { text } => Some(text.clone()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join(" "),
                    AgentMessage::ToolResult { content, .. } => content.clone(),
                };
                let wrapped = if is_user_message {
                    // Operator interjection: the operator steered mid-flight.
                    // The timestamp is when the planner ran (after the
                    // tool/stream completed), so the input was buffered
                    // BEFORE this time — the model can see it predates work
                    // done since.
                    AgentMessage::User {
                        content: format!(
                            "[operator interjection — buffered before {arrived_at_utc}, \
                             mid-turn during an active response; treat as a correction \
                             to the current trajectory, not a new task] {inner_content}"
                        ),
                    }
                } else {
                    // Non-operator driver input (watch/dialogue/mailbox): the
                    // notification text already identifies the source. A
                    // simpler mid-turn marker without operator attribution.
                    AgentMessage::User {
                        content: format!(
                            "[mid-turn — buffered before {arrived_at_utc}] {inner_content}"
                        ),
                    }
                };
                let _ = events
                    .send(AgentEvent::MessageStart {
                        message: wrapped.clone(),
                    })
                    .await;
                messages.push(wrapped.clone());
                let _ = events
                    .send(AgentEvent::MessageEnd {
                        message: wrapped.clone(),
                    })
                    .await;
                let _ = events
                    .send(AgentEvent::Interjected { message: wrapped })
                    .await;
            }
            Action::External(AgentInput::UserMessage(msg, ticket, effort)) => {
                // spec mu-046 WP4: a journaled ask's ticket joins the
                // current ask's pending set; it is drained into the
                // terminal Done below (back-to-back asks that share
                // one LLM call share one Done — each ticket still
                // gets its own receipt, paired to that Done).
                if let Some(t) = ticket {
                    pending_tickets.push(*t);
                }
                // mu-vcbm: a `/effort` change rides in with the ask and
                // updates the standing effort stickily — it stays in
                // force for this and subsequent turns until changed.
                if let Some(e) = effort {
                    current_effort = Some(e);
                }
                let _ = events
                    .send(AgentEvent::MessageStart {
                        message: msg.clone(),
                    })
                    .await;
                messages.push(msg.clone());
                let _ = events.send(AgentEvent::MessageEnd { message: msg }).await;
                if should_push_invoke_llm(&queue) {
                    queue.push_back(Action::InvokeLlm);
                }
            }
            Action::External(AgentInput::Cancel) => {
                return Outcome::Cancelled;
            }
            Action::External(AgentInput::CancelOutstanding { .. }) => {
                continue;
            }
            Action::External(AgentInput::ClearContext { reason }) => {
                // mu-lzkv6: same reset as the idle-drain arm — a clear
                // that arrived mid-round (buffered during tool execution)
                // applies before the next model call. Trailing unanswered
                // user messages survive (clear-race fix).
                apply_context_clear(&mut messages, &mut tool_history);
                compaction_baseline = None;
                feedback_anchor = None;
                context_epoch += 1;
                let _ = events.send(AgentEvent::ContextCleared { reason }).await;
                continue;
            }
            Action::External(AgentInput::SwitchProvider {
                provider: new,
                provider_kind: new_kind,
                model: new_model,
                max_output_tokens: new_max_output,
                context_soft_limit: new_soft,
                context_hard_limit: new_hard,
            }) => {
                // mu-loop-buffered-switchprovider-drop-425f: a provider switch
                // that arrives while a provider stream / tool dispatch is in
                // progress is buffered as an Action::External. It still must be
                // applied before the next queued user/wakeup turn runs; treating
                // this arm as unreachable silently dropped mid-run switches.
                let old_kind: Arc<str> = Arc::from(current_provider_kind.as_ref());
                let old_model: Arc<str> = Arc::from(current_model.as_ref());
                provider = new;
                current_provider_kind = new_kind.clone();
                current_model = new_model.clone();
                current_max_output_tokens = new_max_output;
                current_context_hard_limit = nonzero_usize(new_hard);
                live_context_soft_limit.store(new_soft, Ordering::Relaxed);
                // mu-wsgx: the old provider's actuals don't transfer (different
                // tokenizer + accounting).
                feedback_anchor = None;
                let _ = events
                    .send(AgentEvent::ProviderSwitched {
                        old_provider_kind: old_kind,
                        old_model,
                        new_provider_kind: new_kind,
                        new_model,
                        // mu-rf9x: re-register the accounting convention for
                        // the provider now in force.
                        usage_semantics: provider.capabilities().usage_semantics,
                        // mu-049: the limits now in force, so the durable log (and
                        // its status projections) follows every switch, not only
                        // `set_route` — a fallback switch made here included
                        max_output_tokens: new_max_output,
                        // the soft limit IN FORCE: the route's, or — unknown —
                        // what the compaction trigger falls back to
                        context_soft_limit: effective_soft_limit(
                            new_soft,
                            config.compaction_threshold,
                        ),
                        context_hard_limit: new_hard,
                    })
                    .await;
            }
            Action::External(AgentInput::MailboxMessage {
                from_session_id,
                message_kind,
                subject,
                seq,
            }) => {
                // mu-07g0 + the mailbox design doc (mu-dialogue-push-mailbox
                // v1): "push is a wake HINT, not the only copy" — the wake
                // carries the sender-authored SUBJECT only; the receiving
                // model decides whether the body is worth its context and
                // retrieves it with the session `mailbox` tool. (The old
                // text referenced `mu_mailbox_read`, a daemon MCP-surface
                // tool sessions don't have; the first live drive cost 9
                // turns of phantom-tool archaeology.)
                let notification = format!(
                    "[Mailbox] New {message_kind} message (seq {seq}) from \
                     {from_session_id}: {subject}\n\
                     Stored durably in your mailbox. To read the full \
                     message: mailbox tool, action=read, seq={seq}."
                );
                let msg = AgentMessage::User {
                    content: notification,
                };
                let _ = events
                    .send(AgentEvent::MessageStart {
                        message: msg.clone(),
                    })
                    .await;
                messages.push(msg.clone());
                let _ = events.send(AgentEvent::MessageEnd { message: msg }).await;
                if should_push_invoke_llm(&queue) {
                    queue.push_back(Action::InvokeLlm);
                }
            }
            Action::External(AgentInput::WatchCompleted { note, summary }) => {
                // mu-watch-tool-wakeup-o03p: a watched command finished.
                // Inject the result as a User message and run the LLM —
                // the same "external attention wakes an idle session"
                // shape as MailboxMessage, but the result is carried
                // INLINE (no go-read-your-mailbox indirection) so it
                // lands directly as the woken turn's motivation. Works
                // whether the session was idle (parked on input_rx.recv)
                // or mid-autonomous-run (queued behind the current work).
                let notification =
                    format!("[Watch] '{note}' finished.\n{summary}\n\nAct on this result.");
                let msg = AgentMessage::User {
                    content: notification,
                };
                let _ = events
                    .send(AgentEvent::MessageStart {
                        message: msg.clone(),
                    })
                    .await;
                messages.push(msg.clone());
                let _ = events.send(AgentEvent::MessageEnd { message: msg }).await;
                if should_push_invoke_llm(&queue) {
                    queue.push_back(Action::InvokeLlm);
                }
            }
            Action::External(AgentInput::DialogueMessage { from, content }) => {
                // mu-dialogue-inbound-wakeup: an inbound dialogue message
                // arrived for this session. Inject it as a User message and
                // run the LLM — same "external attention wakes a session"
                // shape as WatchCompleted, carried INLINE so the message
                // lands directly as the woken turn's motivation. The model
                // sees who spoke and what they said, plus a nudge that it
                // may reply on the same channel.
                let notification = format!(
                    "[Dialogue] {from}: {content}\n\n\
                     You may reply with dialogue_say if appropriate."
                );
                let msg = AgentMessage::User {
                    content: notification,
                };
                let _ = events
                    .send(AgentEvent::MessageStart {
                        message: msg.clone(),
                    })
                    .await;
                messages.push(msg.clone());
                let _ = events.send(AgentEvent::MessageEnd { message: msg }).await;
                if should_push_invoke_llm(&queue) {
                    queue.push_back(Action::InvokeLlm);
                }
            }
            Action::External(AgentInput::StartAutonomous { goal, options }) => {
                let autonomy_snapshot = capability
                    .lock()
                    .ok()
                    .map(|c| c.autonomy.clone())
                    .unwrap_or(AutonomyCapability::Disallowed);
                let (max_iterations, max_wall_clock_ms, max_total_tool_calls) =
                    match autonomy_snapshot {
                        AutonomyCapability::Allowed {
                            max_iterations,
                            max_wall_clock_ms,
                            max_total_tool_calls_in_autonomy,
                            ..
                        } => (
                            max_iterations,
                            max_wall_clock_ms,
                            max_total_tool_calls_in_autonomy,
                        ),
                        AutonomyCapability::Disallowed => {
                            let _ = events
                                .send(AgentEvent::Callout {
                                    category: "warning".to_owned(),
                                    title: "start_autonomous refused".to_owned(),
                                    body: serde_json::json!({
                                        "reason": "autonomy: Disallowed (INV-1)",
                                    }),
                                    theme: Some("warning".to_owned()),
                                    context_refs: vec!["spec:mu-036".to_owned()],
                                })
                                .await;
                            continue;
                        }
                    };

                if has_queued_turn_chain_action(&queue) {
                    queue.push_back(Action::External(AgentInput::StartAutonomous {
                        goal,
                        options,
                    }));
                    continue;
                }

                let effective_max_iterations = options
                    .max_iterations
                    .map(|o| o.min(max_iterations))
                    .unwrap_or(max_iterations);

                mode = RunMode::Autonomous {
                    iteration: 1,
                    goal: goal.clone(),
                    options: options.clone(),
                    started_at: Instant::now(),
                    tool_calls_consumed: 0,
                };

                if let RunMode::Autonomous {
                    iteration,
                    goal: g,
                    options: opts,
                    started_at,
                    tool_calls_consumed,
                } = &mode
                {
                    let _ = effective_max_iterations;
                    let _ = (iteration, g, opts, started_at, tool_calls_consumed);
                }

                let _ = events
                    .send(AgentEvent::AutonomousIterationStarted {
                        iteration: 1,
                        motivation: format!("Autonomous goal: {goal}"),
                    })
                    .await;

                let goal_msg = AgentMessage::User { content: goal };
                let _ = events
                    .send(AgentEvent::MessageStart {
                        message: goal_msg.clone(),
                    })
                    .await;
                messages.push(goal_msg.clone());
                let _ = events
                    .send(AgentEvent::MessageEnd { message: goal_msg })
                    .await;
                queue.push_back(Action::InvokeLlm);
                let _ = (max_wall_clock_ms, max_total_tool_calls);
            }
            Action::External(AgentInput::ScheduleWakeup {
                wake_at_unix_ms,
                reason,
            }) => {
                // mu-036 Phase C (mu-7zn). schedule_wakeup is only
                // meaningful mid-autonomous-run: the spec frames
                // Sleeping as a sub-state of an autonomous loop ("on
                // wake, return to RunMode::Autonomous"). Outside that
                // context there is no iteration to resume, so decline
                // with a warning callout rather than invent a new
                // "sleep then idle" semantic (spec-boundary discipline).
                // The dispatch handler already gates the capability.
                let (iteration, goal, options, auto_started_at, tool_calls_consumed) = match &mode {
                    RunMode::Autonomous {
                        iteration,
                        goal,
                        options,
                        started_at,
                        tool_calls_consumed,
                    } => (
                        *iteration,
                        goal.clone(),
                        options.clone(),
                        *started_at,
                        *tool_calls_consumed,
                    ),
                    _ => {
                        let _ = events
                            .send(AgentEvent::Callout {
                                category: "warning".to_owned(),
                                title: "schedule_wakeup ignored".to_owned(),
                                body: serde_json::json!({
                                    "reason": "session is not in autonomous mode; \
                                               schedule_wakeup is only honored mid-run",
                                }),
                                theme: Some("warning".to_owned()),
                                context_refs: vec!["spec:mu-036".to_owned()],
                            })
                            .await;
                        continue;
                    }
                };

                // Resolve the wall-clock wake target to a monotonic
                // deadline. `wake_at_unix_ms` is already absolute (the
                // daemon resolved any `sleep_for_ms` before sending).
                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                let sleep_ms = wake_at_unix_ms.saturating_sub(now_ms);
                let wake_at = Instant::now() + Duration::from_millis(sleep_ms);

                // INV-6: bracket the current iteration with a Completed
                // before parking (the iteration's chosen action was "go
                // to sleep"; it continues logically as N+1 on wake).
                let _ = events
                    .send(AgentEvent::AutonomousIterationCompleted {
                        iteration,
                        outcome: AutonomousIterationOutcome::Continue,
                    })
                    .await;
                // Durable park marker (INV-5 / audit trail). No wire
                // notification — not part of mu-036's wire surface.
                let _ = events
                    .send(AgentEvent::AutonomousScheduledWakeup {
                        wake_at_unix_ms,
                        reason: reason.clone(),
                    })
                    .await;

                mode = RunMode::Sleeping {
                    wake_at,
                    reason: reason.clone(),
                    iteration,
                    goal,
                    options,
                    started_at: auto_started_at,
                    tool_calls_consumed,
                };

                // Park: hold a tokio sleep future. While here we make no
                // provider or tool calls (INV-5). A Cancel still
                // terminates promptly; other inputs are buffered and
                // replayed after wake. Long sleeps are the whole point
                // (overnight watchdogs), so the sleep stays cancellable.
                let sleep = tokio::time::sleep_until(tokio::time::Instant::from_std(wake_at));
                tokio::pin!(sleep);
                let mut buffered: Vec<AgentInput> = Vec::new();
                let cancelled = loop {
                    tokio::select! {
                        _ = &mut sleep => break false,
                        maybe = input_rx.recv() => match maybe {
                            Some(AgentInput::Cancel) => break true,
                            Some(AgentInput::CancelOutstanding { .. }) => {}
                            Some(other) => buffered.push(other),
                            None => break true, // channel closed → shut down
                        }
                    }
                };

                if cancelled {
                    let _ = events
                        .send(AgentEvent::AutonomousTerminated {
                            reason: AutonomousTerminationReason::Cancelled,
                        })
                        .await;
                    return Outcome::Cancelled;
                }

                // Woke naturally. Recover the suspended autonomous
                // context from the Sleeping mode.
                let (iteration, goal, options, auto_started_at, tool_calls_consumed) = match mode {
                    RunMode::Sleeping {
                        iteration,
                        goal,
                        options,
                        started_at,
                        tool_calls_consumed,
                        ..
                    } => (iteration, goal, options, started_at, tool_calls_consumed),
                    _ => unreachable!("mode is Sleeping inside the wakeup handler"),
                };

                // INV-2 / INV-5: re-check bounds on wake. Wall-clock
                // kept accruing while we slept, so a session that slept
                // past max_wall_clock_ms terminates here rather than
                // running another iteration.
                let next_iter = iteration.saturating_add(1);
                let (cap_max_iter, cap_max_wall, cap_max_tools) = {
                    let cap = capability.lock().ok();
                    match cap.as_ref().map(|c| c.autonomy.clone()) {
                        Some(AutonomyCapability::Allowed {
                            max_iterations,
                            max_wall_clock_ms,
                            max_total_tool_calls_in_autonomy,
                            ..
                        }) => (
                            max_iterations,
                            max_wall_clock_ms,
                            max_total_tool_calls_in_autonomy,
                        ),
                        _ => (0, 0, 0),
                    }
                };
                let effective_max_iter = options
                    .max_iterations
                    .map(|o| o.min(cap_max_iter))
                    .unwrap_or(cap_max_iter);
                let elapsed_ms_total = auto_started_at.elapsed().as_millis() as u64;
                let terminal_reason: Option<AutonomousTerminationReason> =
                    if next_iter > effective_max_iter {
                        Some(AutonomousTerminationReason::IterationCap)
                    } else if elapsed_ms_total >= cap_max_wall {
                        Some(AutonomousTerminationReason::WallClockExpired)
                    } else if tool_calls_consumed >= cap_max_tools {
                        Some(AutonomousTerminationReason::ToolCallCapExhausted)
                    } else {
                        None
                    };

                // Replay inputs buffered during the sleep so nothing is
                // lost, whether we resume or terminate.
                for input in buffered {
                    queue.push_back(Action::External(input));
                }

                if let Some(reason_term) = terminal_reason {
                    let _ = events
                        .send(AgentEvent::AutonomousTerminated {
                            reason: reason_term,
                        })
                        .await;
                    mode = RunMode::Idle;
                    let elapsed_ms = started_at.map(|t| t.elapsed().as_millis() as u64);
                    let stop_reason = last_stop_reason.take().unwrap_or(StopReason::EndTurn);
                    let _ = events
                        .send(AgentEvent::Done {
                            stop_reason,
                            turn_count,
                            usage: aggregated_usage.take(),
                            elapsed_ms,
                            command_receipts: std::mem::take(pending_tickets),
                        })
                        .await;
                    started_at = None;
                    turn_count = 0;
                    tool_history.clear();
                    continue;
                }

                // Resume the autonomous run at iteration N+1, injecting
                // the wake reason as the next iteration's motivation
                // (spec §"Wake-up scheduling").
                mode = RunMode::Autonomous {
                    iteration: next_iter,
                    goal,
                    options,
                    started_at: auto_started_at,
                    tool_calls_consumed,
                };
                let _ = events
                    .send(AgentEvent::AutonomousIterationStarted {
                        iteration: next_iter,
                        motivation: reason.clone(),
                    })
                    .await;
                let wake_msg = AgentMessage::User { content: reason };
                let _ = events
                    .send(AgentEvent::MessageStart {
                        message: wake_msg.clone(),
                    })
                    .await;
                messages.push(wake_msg.clone());
                let _ = events
                    .send(AgentEvent::MessageEnd { message: wake_msg })
                    .await;
                if should_push_invoke_llm(&queue) {
                    queue.push_back(Action::InvokeLlm);
                }
            }
            Action::InvokeLlm => {
                // mu-htbz0: owned by this arm (not by handle_invoke_llm) so
                // driver inputs drained during the stream survive the abort
                // exits — the OutstandingCancelled and Error arms below
                // requeue them after clearing the queue, instead of silently
                // dropping the operator's message with the aborted ask.
                // mu-049: taken FIRST, so the inputs a capped call carried
                // into this re-issued call are salvaged by the pre-dispatch
                // exits below too (the turn cap, the over-window refusal),
                // never orphaned in the carry.
                let mut invoke_buffered: Vec<AgentInput> = std::mem::take(&mut carried_buffered);
                // mu-048: the spend ceiling. The call that crossed it has
                // already run and been recorded; the NEXT one is refused
                // and the ask ends with BudgetCap carrying the figure. An
                // autonomous (or parked) run is terminated first, as the
                // turn cap does, so the daemon-side autonomy gate clears.
                if let Some(meter) = spend_meter.as_ref().filter(|m| m.reached()) {
                    tracing::warn!(
                        spent = meter.spent_usd(),
                        max = meter.ceiling().max_usd(),
                        "spend ceiling reached: {}",
                        meter.describe()
                    );
                    // the figure, for the caller (`mu ask` prints it and
                    // exits 3; a frontend shows it): the Done that follows
                    // carries usage, not dollars
                    let _ = events
                        .send(AgentEvent::Callout {
                            category: "spend".to_owned(),
                            title: "spend ceiling reached".to_owned(),
                            body: serde_json::json!({
                                "spent_usd": meter.spent_usd(),
                                "max_usd": meter.ceiling().max_usd(),
                                "lanes": meter.ceiling().lanes(),
                                "summary": meter.describe(),
                            }),
                            theme: Some("warning".to_owned()),
                            context_refs: vec!["spec:mu-048".to_owned()],
                        })
                        .await;
                    if !matches!(mode, RunMode::Idle | RunMode::Asking) {
                        let _ = events
                            .send(AgentEvent::AutonomousTerminated {
                                reason: AutonomousTerminationReason::BudgetExhausted,
                            })
                            .await;
                        mode = RunMode::Idle;
                    }
                    let elapsed_ms = started_at.map(|t| t.elapsed().as_millis() as u64);
                    let _ = events
                        .send(AgentEvent::Done {
                            stop_reason: StopReason::BudgetCap,
                            turn_count,
                            usage: aggregated_usage.take(),
                            elapsed_ms,
                            command_receipts: std::mem::take(pending_tickets),
                        })
                        .await;
                    started_at = None;
                    turn_count = 0;
                    tool_history.clear();
                    last_stop_reason = None;
                    // the ceiling ends the ask, not the operator's queued
                    // inputs (mu-htbz0): they open the next ask, which the
                    // still-reached ceiling refuses at its first call
                    // (mu-049: and the inputs a capped call carried into a
                    // re-issued call the ceiling now refuses)
                    for input in salvage_queued_driver_inputs(&mut queue)
                        .into_iter()
                        .chain(invoke_buffered.drain(..))
                    {
                        queue.push_back(Action::External(input));
                    }
                    continue;
                }
                // mu-048: an armed ceiling must be able to meter the lane the
                // next call goes to, and must still know what the session
                // has spent. Checked BEFORE dispatch, independently of
                // whether the provider will report usage, so a switch to an
                // unpriceable lane never runs a call under a ceiling the
                // caller believes is in force — and once a call has gone
                // unaccounted (below), the meter fails closed for the rest
                // of the session, or every new ask would run one unmetered
                // call. Queued driver inputs survive.
                if let (Some(meter), Some(cards)) = (spend_meter.as_ref(), rate_cards) {
                    if let Err(e) = meter.preflight(cards, &current_provider_kind, &current_model) {
                        let m = e.to_string();
                        let _ = events.send(AgentEvent::Error { message: m.clone() }).await;
                        terminate_autonomous_error_if_active(&events, &mut mode, m).await;
                        let elapsed_ms = started_at.map(|t| t.elapsed().as_millis() as u64);
                        let _ = events
                            .send(AgentEvent::Done {
                                stop_reason: StopReason::Error,
                                turn_count,
                                usage: aggregated_usage.take(),
                                elapsed_ms,
                                command_receipts: std::mem::take(pending_tickets),
                            })
                            .await;
                        started_at = None;
                        turn_count = 0;
                        tool_history.clear();
                        last_stop_reason = None;
                        for input in salvage_queued_driver_inputs(&mut queue)
                            .into_iter()
                            .chain(invoke_buffered.drain(..))
                        {
                            queue.push_back(Action::External(input));
                        }
                        continue;
                    }
                }
                // mu-779s: iteration cap check with progressive warnings
                // and dynamic cap (None = disabled)
                let reserved_turns = 2u32;
                let (warning_threshold, cap_enabled) = if let Some(max) = config.max_turns {
                    (max.saturating_sub(reserved_turns), true)
                } else {
                    (0, false)
                };

                // Emit progressive warnings at 75% and 90% of cap
                // Only warn if the cap is enabled and large enough to have meaningful thresholds
                if cap_enabled && warning_threshold > 0 {
                    let warning_threshold_75 = (warning_threshold as f64 * 0.75).ceil() as u32;
                    let warning_threshold_90 = (warning_threshold as f64 * 0.90).ceil() as u32;

                    if turn_count >= warning_threshold_90 && turn_count < warning_threshold_90 + 1 {
                        let _ = events
                            .send(AgentEvent::Callout {
                                category: "warning".to_owned(),
                                title: "iteration cap approaching".to_owned(),
                                body: serde_json::json!({
                                    "turn_count": turn_count,
                                    "warning_threshold": warning_threshold,
                                    "reserved_turns": reserved_turns,
                                    "reason": "90% of turn budget exhausted"
                                }),
                                theme: Some("warning".to_owned()),
                                context_refs: vec!["spec:mu-003".to_owned()],
                            })
                            .await;
                    } else if turn_count >= warning_threshold_75
                        && turn_count < warning_threshold_75 + 1
                    {
                        let _ = events
                            .send(AgentEvent::Callout {
                                category: "info".to_owned(),
                                title: "iteration cap approaching".to_owned(),
                                body: serde_json::json!({
                                    "turn_count": turn_count,
                                    "warning_threshold": warning_threshold,
                                    "reserved_turns": reserved_turns,
                                    "reason": "75% of turn budget exhausted"
                                }),
                                theme: Some("info".to_owned()),
                                context_refs: vec!["spec:mu-003".to_owned()],
                            })
                            .await;
                    }
                }

                // Check cap (only if enabled)
                // mu-779s: Some(0) means disable cap (per protocol doc).
                // Only cap if Some(n) where n > 0.
                if config.max_turns.is_some_and(|n| n > 0)
                    && turn_count >= config.max_turns.unwrap_or(0)
                {
                    // A cap trip during an autonomous (or parked) run must
                    // ALSO terminate the run — AutonomousTerminated is what
                    // clears the daemon-side autonomy_active gate. Without
                    // it the session wedges: the TUI says "say continue"
                    // while ask_session is refused (bead
                    // mu-autonomy-turn-budget-wedge-6tnp). Terminated first,
                    // Done second, matching the autonomous terminal path.
                    if !matches!(mode, RunMode::Idle | RunMode::Asking) {
                        let _ = events
                            .send(AgentEvent::AutonomousTerminated {
                                reason: AutonomousTerminationReason::TurnBudgetExhausted,
                            })
                            .await;
                        mode = RunMode::Idle;
                    }
                    // mu-779s: distinguish iteration-cap exit from natural
                    // end_turn so downstream consumers (TUI, transcript,
                    // telemetry) can surface "turn budget exhausted" rather
                    // than reporting a normal conversation end.
                    let elapsed_ms = started_at.map(|t| t.elapsed().as_millis() as u64);
                    let _ = events
                        .send(AgentEvent::Done {
                            stop_reason: StopReason::IterationCap,
                            turn_count,
                            usage: aggregated_usage.take(),
                            elapsed_ms,
                            command_receipts: std::mem::take(pending_tickets),
                        })
                        .await;
                    started_at = None;
                    turn_count = 0;
                    tool_history.clear();
                    last_stop_reason = None;
                    queue.clear();
                    // mu-049: inputs a capped call carried into this
                    // re-issued call open the next ask instead of vanishing
                    for input in invoke_buffered.drain(..) {
                        queue.push_back(Action::External(input));
                    }
                    continue;
                }
                if started_at.is_none() {
                    started_at = Some(Instant::now());
                    // mu-rb4u: a fresh ask gets a fresh empty-turn budget.
                    consecutive_empty_turns = 0;
                    // mu-ucjhg: and a fresh guard-refusal budget.
                    consecutive_guard_refused_rounds = 0;
                }
                turn_count += 1;
                let _ = events.send(AgentEvent::TurnStart).await;

                // mu-frvot: the last turn the cap allows is an ANSWER turn:
                // the rope gets a trailing User span (FINAL_ANSWER_PREAMBLE)
                // below, so the budget ends in a reply rather than in a tool
                // call nobody will execute. Tool definitions stay attached —
                // the history holds tool blocks and Anthropic refuses such a
                // request without them — so the instruction is what withholds
                // tools. A model that emits a tool call anyway is handled by
                // the ordinary path and then trips the cap above.
                // Only once a budget has actually been spent: with a cap of
                // one there is no earlier turn, the single turn runs as it
                // always did, and an answer given on it is a plain EndTurn.
                let final_answer_turn = config.final_answer_turn
                    && config.max_turns.is_some_and(|n| n > 1 && turn_count >= n);
                if final_answer_turn {
                    let _ = events
                        .send(AgentEvent::Callout {
                            category: "info".to_owned(),
                            title: "final answer turn".to_owned(),
                            body: serde_json::json!({
                                "turn_count": turn_count,
                                "max_turns": config.max_turns,
                                "reason": "turn budget spent: model told to answer without tools"
                            }),
                            theme: Some("info".to_owned()),
                            context_refs: vec!["bead:mu-frvot".to_owned()],
                        })
                        .await;
                }
                let tool_specs: Vec<ToolSpec> = tools.iter().map(|t| t.spec()).collect();

                let renderer = provider.renderer();
                let cache_strategy = provider.cache_strategy();

                if let Some(Some(complete)) = bg_compaction.try_take().await {
                    // mu-lzkv6: a completion spawned before a ClearContext
                    // describes the CLEARED conversation — installing it
                    // would resurrect the cleared context. Drop it.
                    if bg_compaction_epoch != context_epoch {
                        tracing::debug!(
                            "dropping stale background compaction from a pre-clear epoch"
                        );
                    } else {
                        let policy_label = provider.compaction_policy().policy_label().to_owned();
                        let tokens_after = renderer.estimate_tokens(&complete.result.rope);
                        let _ = events
                            .send(AgentEvent::CompactionAssembly {
                                model_call_id: model_call_id + 1,
                                policy_id: policy_label,
                                tokens_before: complete.result.tokens_before,
                                tokens_after,
                                decisions: complete.result.decisions.clone(),
                                wall_clock_us: complete.result.wall_clock_us,
                                // mu-a79g: the trigger captured when this
                                // bg compaction was SPAWNED (a prior turn),
                                // not this turn's values — replayed off the
                                // completion so the event describes the
                                // compaction that actually ran.
                                predicted_tokens: complete.trigger.predicted_tokens,
                                compaction_threshold: complete.trigger.compaction_threshold,
                                output_reserve: complete.trigger.output_reserve,
                            })
                            .await;
                        compaction_baseline = Some(CompactionBaseline {
                            rope: complete.result.rope,
                            messages_at_spawn: complete.messages_at_spawn,
                        });
                    }
                }

                let rope: RetainedRope = match &compaction_baseline {
                    Some(b) => crate::context::append_messages_to_baseline(
                        &b.rope,
                        b.messages_at_spawn,
                        &messages,
                    ),
                    None => crate::context::assemble_rope_with_context(
                        config.system_prompt.as_deref(),
                        config.project_context.as_ref(),
                        &messages,
                        &tool_specs,
                    ),
                };

                // mu-uz0n / mu-0x5i: implicit capability discovery — rank
                // this turn's intent against the session's capability
                // surface and anchor the qualifying hits to the user
                // message they were ranked for. Covers both assembly
                // paths above since it post-processes the rope.
                let rope: RetainedRope = match &config.discover_hints {
                    Some(hints) => {
                        use crate::context::capability_hints as caphints;
                        // Prune first: a record whose anchoring user span
                        // compaction dropped is no longer in context, so it
                        // must stop suppressing its own capabilities.
                        capability_hints
                            .retain(|h| caphints::rope_has_anchor(&rope, h.anchor_msg_idx));
                        // This turn's anchor is the LAST user message; its
                        // index is what the rope's `msg-{idx}-user` span id
                        // is built from.
                        // `enabled` is read LIVE (session.set_config writes
                        // it), so a mid-session `/config` flip takes effect
                        // on the next turn. Turning it off stops NEW hints;
                        // hints already anchored stay put rather than
                        // rewriting the prefix and dropping the cache.
                        let anchor = hints
                            .live
                            .enabled()
                            .then(|| {
                                messages
                                    .iter()
                                    .rposition(|m| matches!(m, AgentMessage::User { .. }))
                            })
                            .flatten();
                        if let Some(idx) = anchor {
                            // Already ranked for this anchor (including a
                            // recorded "nothing to say") ⇒ don't rank again
                            // on every tool round of the same ask.
                            let ranked = capability_hints.iter().any(|h| h.anchor_msg_idx == idx);
                            if !ranked {
                                let intent = match &messages[idx] {
                                    AgentMessage::User { content } => content.to_string(),
                                    // rposition matched User; unreachable in
                                    // practice, and an empty intent ranks to
                                    // None rather than misbehaving.
                                    _ => String::new(),
                                };
                                let already: std::collections::HashSet<String> = capability_hints
                                    .iter()
                                    .flat_map(|h| h.paths.iter().cloned())
                                    .collect();
                                let snapshot =
                                    capability.lock().map(|c| c.clone()).unwrap_or_default();
                                // Read the tunables once per rank, not per
                                // use, so one turn can't straddle a
                                // concurrent `session.set_config` write.
                                let limit = hints.live.limit();
                                let min_score_ratio = hints.live.min_score_ratio();
                                let ranked = if hints.live.semantic() {
                                    // Semantic ranking makes a blocking HTTP
                                    // embed call; keep it off the tokio
                                    // worker (same posture as kx recall
                                    // below).
                                    let tools = tools.clone();
                                    let skills = hints.skills.clone();
                                    tokio::task::spawn_blocking(move || {
                                        caphints::rank_hint(
                                            &tools,
                                            &snapshot,
                                            &skills,
                                            &intent,
                                            &caphints::RankOptions {
                                                limit,
                                                min_score_ratio,
                                                already: &already,
                                                semantic: true,
                                            },
                                        )
                                    })
                                    .await
                                    .unwrap_or(None)
                                } else {
                                    caphints::rank_hint(
                                        &tools,
                                        &snapshot,
                                        &hints.skills,
                                        &intent,
                                        &caphints::RankOptions {
                                            limit,
                                            min_score_ratio,
                                            already: &already,
                                            semantic: false,
                                        },
                                    )
                                };
                                let (text, paths) = match ranked {
                                    Some((text, paths)) => (Some(text), paths),
                                    None => (None, Vec::new()),
                                };
                                capability_hints.push(caphints::InjectedHint {
                                    anchor_msg_idx: idx,
                                    text,
                                    paths,
                                });
                            }
                        }
                        caphints::with_hints(&rope, &capability_hints)
                    }
                    None => rope,
                };

                // Prompt-time kx document recall: same transient-span pattern as
                // capability hints, but backed by `agent kx recall` so relevant
                // experiment/spec/markdown pointers show up without the operator
                // remembering to ask for them. Memoized per intent; disabled by
                // default because it may call the configured embedder.
                let rope: RetainedRope = match &config.kx_hints {
                    Some(kx) => {
                        let intent = messages.iter().rev().find_map(|m| match m {
                            AgentMessage::User { content } => Some(content.as_str()),
                            _ => None,
                        });
                        match intent {
                            Some(intent) => {
                                let stale = kx_hint_memo
                                    .as_ref()
                                    .is_none_or(|(memo_intent, _)| memo_intent != intent);
                                if stale {
                                    // `render_for_intent` shells out to `agent kx
                                    // recall` and blocks on the child process; run it
                                    // on the blocking pool so it never stalls a tokio
                                    // worker (cancellation, config switches, etc.).
                                    let kx = kx.clone();
                                    let recall_intent = intent.to_owned();
                                    let hint = tokio::task::spawn_blocking(move || {
                                        kx.render_for_intent(&recall_intent)
                                    })
                                    .await
                                    .unwrap_or(None);
                                    kx_hint_memo = Some((intent.to_owned(), hint));
                                }
                                match kx_hint_memo.as_ref().and_then(|(_, h)| h.as_deref()) {
                                    Some(hint) => {
                                        crate::context::kx_hints::with_kx_hint_after_last_user(
                                            &rope, hint,
                                        )
                                    }
                                    None => rope,
                                }
                            }
                            None => rope,
                        }
                    }
                    None => rope,
                };

                // mu-pcvqx: prompt-relevant memory recall. The session-start
                // kernel is prompt-agnostic by construction (it runs before
                // any prompt exists), so THIS is where task-relevant memory
                // enters: rank the last user message through `agent memory
                // recall`, keep only hits above the floor, and anchor them
                // to that user span. Same anchoring/dedup discipline as the
                // capability hints above; same subprocess posture as kx.
                let rope: RetainedRope = match &config.memory_hints {
                    Some(mh) => {
                        use crate::context::capability_hints::rope_has_anchor;
                        use crate::context::memory_hints as memhints;
                        memory_hints.retain(|h| rope_has_anchor(&rope, h.anchor_msg_idx));
                        let anchor = messages
                            .iter()
                            .rposition(|m| matches!(m, AgentMessage::User { .. }));
                        if let Some(idx) = anchor {
                            let ranked = memory_hints.iter().any(|h| h.anchor_msg_idx == idx);
                            if !ranked {
                                let intent = match &messages[idx] {
                                    AgentMessage::User { content } => content.to_string(),
                                    _ => String::new(),
                                };
                                let already: std::collections::HashSet<String> = memory_hints
                                    .iter()
                                    .flat_map(|h| h.keys.iter().cloned())
                                    .collect();
                                // `render_for_intent` shells out and blocks on
                                // the child (embedder round-trip); keep it off
                                // the tokio worker.
                                let mh = mh.clone();
                                let ranked = tokio::task::spawn_blocking(move || {
                                    mh.render_for_intent(&intent, &already)
                                })
                                .await
                                .unwrap_or(None);
                                let (text, keys) = match ranked {
                                    Some((text, keys)) => (Some(text), keys),
                                    None => (None, Vec::new()),
                                };
                                memory_hints.push(memhints::InjectedMemoryHint {
                                    anchor_msg_idx: idx,
                                    text,
                                    keys,
                                });
                            }
                        }
                        memhints::with_memory_hints(&rope, &memory_hints)
                    }
                    None => rope,
                };

                let pre_compaction_tokens = renderer.estimate_tokens(&rope);
                // mu-context-limits-wire phase 2: read the LIVE soft limit
                // from the shared handle (the daemon's session.set_config
                // updates it), not the spawn-time config, so a mid-session
                // change takes effect. `0` ⇒ unset → fall back to the
                // spawn config, then DEFAULT_COMPACTION_THRESHOLD.
                let compaction_threshold = match live_context_soft_limit.load(Ordering::Relaxed) {
                    0 => config
                        .compaction_threshold
                        .unwrap_or(DEFAULT_COMPACTION_THRESHOLD),
                    n => n as usize,
                };
                // mu-wsgx: the trigger compares a feedback-predicted
                // prompt total, not the raw estimate. The incident
                // measure (session c76f6949): raw estimate ran ~15%
                // low (uncounted request framing + chars/4 vs BPE),
                // so the 150K trigger actually fired at ~176K provider
                // tokens — 88% of the window. The predictor anchors on
                // the provider's exact accounting and only estimates
                // the delta.
                let predicted_tokens =
                    predicted_prompt_total(feedback_anchor.as_ref(), pre_compaction_tokens);
                // mu-ub6q: honor the provider's send constraint
                // `input + output ≤ window`. The next request sends
                // `predicted_tokens` of input and lets the model generate
                // up to its output budget on top, so compact while the
                // input still leaves room — fire when
                // `predicted + reserve > threshold`. Without this a soft
                // limit at the window is unreachable: input+output
                // overflows and the provider errors mid-stream before the
                // input-only total can cross `compaction_threshold`, so
                // compaction never runs. (The rope itself can hold more
                // than the window; only what we SEND is constrained.)
                //
                // Cap the reservation at the compaction target
                // (`threshold/2`): some models report an output budget as
                // large as their whole window (e.g. ollama qwen/glm:
                // max_output == context). Reserving that verbatim drives
                // the effective trigger to 0 — compact-every-turn with no
                // input budget, a dead session. The target is the most
                // compaction can recover to, so a reservation beyond it
                // can never be satisfied anyway; clamping there keeps a
                // working budget (effective ≥ threshold/2 > 0) and leaves
                // the common case (max_output ≪ threshold) untouched.
                let target_tokens = compaction_threshold / 2;
                let output_reserve = current_max_output_tokens.min(target_tokens);
                let effective_threshold = compaction_threshold.saturating_sub(output_reserve);
                // mu-a79g: capture the trigger inputs so the emitted
                // CompactionAssembly is self-describing — for the async
                // path these ride through BgCompaction to the later emit
                // turn (the values aren't in scope there).
                let compaction_trigger = CompactionTrigger {
                    predicted_tokens,
                    compaction_threshold,
                    output_reserve,
                };
                let rope = if predicted_tokens > effective_threshold {
                    let policy = config
                        .compaction_policy_override
                        .clone()
                        .unwrap_or_else(|| provider.compaction_policy());
                    // `target_tokens` (the post-compaction goal) is
                    // computed above and shared with the reservation cap.
                    if policy.is_async() && bg_compaction.can_start() {
                        bg_compaction_epoch = context_epoch;
                        bg_compaction.start(
                            policy.clone(),
                            rope.clone(),
                            target_tokens,
                            messages.len(),
                            compaction_trigger,
                        );
                        rope
                    } else {
                        // mu-mu-solo-loop-terminate-5ek5: the sync
                        // compact runs INLINE in the loop task, so a
                        // panicking policy (e.g. tiktoken over a
                        // pathological span in the 2026-06-07 incident)
                        // would unwind the whole loop — input channel
                        // closed, every later ask -32603. The async
                        // path already tolerates panics (JoinError →
                        // "no compaction this round"); give the inline
                        // path the same contract: panic → continue
                        // with the un-compacted rope, loudly.
                        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            policy.compact(&rope, target_tokens)
                        })) {
                            Ok(result) => {
                                let _ = events
                                    .send(AgentEvent::CompactionAssembly {
                                        model_call_id: model_call_id + 1,
                                        policy_id: policy.policy_label().to_owned(),
                                        tokens_before: pre_compaction_tokens,
                                        tokens_after: renderer.estimate_tokens(&result.rope),
                                        decisions: result.decisions.clone(),
                                        wall_clock_us: result.wall_clock_us,
                                        // mu-a79g: this turn's trigger,
                                        // in scope on the sync path.
                                        predicted_tokens: compaction_trigger.predicted_tokens,
                                        compaction_threshold: compaction_trigger
                                            .compaction_threshold,
                                        output_reserve: compaction_trigger.output_reserve,
                                    })
                                    .await;
                                compaction_baseline = Some(CompactionBaseline {
                                    rope: result.rope.clone(),
                                    messages_at_spawn: messages.len(),
                                });
                                result.rope
                            }
                            Err(panic) => {
                                let _ = events
                                    .send(AgentEvent::Callout {
                                        category: "warning".to_owned(),
                                        title: "compaction policy panicked".to_owned(),
                                        body: serde_json::json!({
                                            "policy": policy.policy_label(),
                                            "panic": execute_tools::panic_message(
                                                panic.as_ref()
                                            ),
                                        }),
                                        theme: Some("warning".to_owned()),
                                        context_refs: vec![
                                            "bead:mu-mu-solo-loop-terminate-5ek5".to_owned()
                                        ],
                                    })
                                    .await;
                                rope
                            }
                        }
                    }
                } else {
                    rope
                };

                // mu-frvot: the answer-turn instruction rides the rope, which
                // is what providers render — the `system_prompt` argument to
                // `Provider::stream` is ignored by every projected provider.
                // Appended AFTER compaction and the hint passes so no policy
                // can drop or reorder it, and LAST, as a User span: it lands
                // after the final tool result as the newest thing the model
                // reads, and — unlike a System span, which Anthropic hoists
                // into the `system` field at the head of the cache prefix —
                // it leaves everything before it byte-identical, so the
                // conversation cache still hits on the answer turn. Hot and
                // non-cacheable: it exists for this one call.
                let rope = if final_answer_turn {
                    let mut rope = rope;
                    rope.push(crate::context::Span::with_cacheable(
                        FINAL_ANSWER_SPAN_ID,
                        crate::context::SpanKind::User,
                        FINAL_ANSWER_PREAMBLE,
                        crate::context::RetentionClass::Hot,
                        false,
                    ));
                    rope
                } else {
                    rope
                };

                let mut projection: ProviderMessages =
                    renderer.render(&rope, ProjectionTarget::AgentView);
                let cache_boundaries = cache_strategy.boundaries(&rope);
                cache_strategy.annotate(&mut projection, &cache_boundaries);
                // mu-814o: digest the cacheable prefix so a full
                // cache invalidation is diagnosable from the JSONL —
                // which call, which span, or renderer drift.
                let (prefix_hash, prefix_span_hashes) =
                    crate::context::prefix_forensics(&projection, &cache_boundaries, &rope);
                let span_count = rope.len() as u32;
                let cache_boundary_count = cache_boundaries.len() as u32;
                let first_span_ids: Vec<String> = rope
                    .spans()
                    .iter()
                    .take(5)
                    .map(|s| s.id.to_string())
                    .collect();
                let provider_label = provider.provider_label().to_owned();

                model_call_id += 1;
                let (user_count, assistant_count, tool_result_count) =
                    count_message_roles(&messages);
                // mu-heqf: size the rope actually being rendered for
                // this call (post-compaction when one ran) section by
                // section, on the renderer's own token scale.
                let context_sizes = renderer.context_sizes(&rope);
                // mu-wsgx: remember what this call's rope estimated
                // at, so the provider's actual for THIS call can be
                // paired with it when usage arrives below.
                let rope_estimate_sent = context_sizes.total as usize;
                let _ = events
                    .send(AgentEvent::ContextAssembly {
                        model_call_id,
                        message_count: messages.len() as u32,
                        user_message_count: user_count,
                        assistant_message_count: assistant_count,
                        tool_result_count,
                        tool_count: tool_specs.len() as u32,
                        context_sizes: Some(context_sizes),
                        renderer: Some(provider_label.clone()),
                        cache_strategy: Some(provider_label),
                        span_count: Some(span_count),
                        cache_boundary_count: Some(cache_boundary_count),
                        first_span_ids,
                        prefix_hash,
                        prefix_span_hashes,
                    })
                    .await;

                let effective_system_prompt = build_effective_system_prompt(
                    config.system_prompt.as_deref(),
                    &session_started_at,
                );

                let predicted_input_tokens =
                    predicted_prompt_total(feedback_anchor.as_ref(), rope_estimate_sent);
                if let Some(message) = over_window_prompt_error(
                    provider.capabilities().truncates_over_window_prompts,
                    current_provider_kind.as_ref(),
                    current_model.as_ref(),
                    predicted_input_tokens,
                    current_max_output_tokens,
                    current_context_hard_limit,
                ) {
                    let _ = events
                        .send(AgentEvent::Callout {
                            category: "warning".to_owned(),
                            title: "prompt exceeds model context window".to_owned(),
                            body: serde_json::json!({
                                "provider": current_provider_kind.as_ref(),
                                "model": current_model.as_ref(),
                                "predicted_input_tokens": predicted_input_tokens,
                                "context_hard_limit": current_context_hard_limit,
                                "reason": "refusing before provider dispatch; this provider silently truncates over-window prompts",
                            }),
                            theme: Some("warning".to_owned()),
                            context_refs: vec!["bead:mu-w8ap".to_owned()],
                        })
                        .await;
                    let _ = events
                        .send(AgentEvent::Error {
                            message: message.clone(),
                        })
                        .await;
                    terminate_autonomous_error_if_active(&events, &mut mode, message.clone()).await;
                    let elapsed_ms = started_at.map(|t| t.elapsed().as_millis() as u64);
                    let _ = events
                        .send(AgentEvent::Done {
                            stop_reason: StopReason::Error,
                            turn_count,
                            usage: aggregated_usage.take(),
                            elapsed_ms,
                            command_receipts: std::mem::take(pending_tickets),
                        })
                        .await;
                    started_at = None;
                    turn_count = 0;
                    tool_history.clear();
                    last_stop_reason = None;
                    queue.clear();
                    // mu-049: inputs a capped call carried into this
                    // re-issued call open the next ask instead of vanishing
                    for input in invoke_buffered.drain(..) {
                        queue.push_back(Action::External(input));
                    }
                    continue;
                }

                // mu-048: how many requests this call dispatched — under a
                // ceiling, every one that did not return an accounted
                // message is unknown money.
                let mut invoke_dispatched: u32 = 0;
                match handle_invoke_llm(
                    provider.as_ref(),
                    effective_system_prompt.as_deref(),
                    current_effort.as_deref(),
                    &projection,
                    &tool_specs,
                    &mut input_rx,
                    &events,
                    &mut invoke_buffered,
                    &mut invoke_dispatched,
                    // mu-048: under a ceiling nothing is retried — a retry
                    // is another billable request after the spend became
                    // unknown, and the overshoot bound is ONE request.
                    spend_meter.is_none(),
                )
                .await
                {
                    Ok(assistant_msg) => {
                        let buffered = invoke_buffered;
                        // mu-048: meter this call under an armed ceiling. The
                        // lane was checked priceable before dispatch; the
                        // card is priced under the live provider's registered
                        // usage semantics, the way mu-047's log projection
                        // prices a call (an actionless turn dropped below is
                        // metered too; the log carries it in the ask's Done
                        // total). A call the provider did not account for
                        // (usage: None) cannot be metered, and an armed
                        // ceiling must never run silently unmetered: the
                        // meter remembers (fails closed for the session) and
                        // the ask ends with an error — AFTER the completed
                        // response is published to history and events like
                        // any other (a text answer is not thrown away for
                        // missing accounting metadata), with its tool calls
                        // refused rather than run unaccounted, each closed by
                        // a synthetic is_error result so the history stays a
                        // valid continuation. Like the sibling error arms
                        // (mu-htbz0), the inputs drained during the call are
                        // requeued, not dropped.
                        // Under a ceiling the message came from the ONE
                        // dispatch (no retry: see above).
                        debug_assert!(spend_meter.is_none() || invoke_dispatched == 1);
                        let spend_refusal: Option<String> = match (spend_meter.as_mut(), rate_cards)
                        {
                            (Some(meter), Some(cards)) => match assistant_msg.usage {
                                None => {
                                    meter.mark_unaccounted(1);
                                    let _ = events
                                        .send(AgentEvent::SpendUnaccounted { calls: 1 })
                                        .await;
                                    Some(format!(
                                            "spend ceiling is armed but the provider reported no usage for this call; \
                                             the call cannot be metered ({})",
                                            meter.describe()
                                        ))
                                }
                                Some(u) => crate::spend::SpendCeiling::card_for(
                                    cards,
                                    &current_provider_kind,
                                    &current_model,
                                )
                                .map(|card| {
                                    let card = card.under_semantics(Some(
                                        &provider.capabilities().usage_semantics,
                                    ));
                                    meter.record(&current_provider_kind, &card, &u)
                                })
                                .err()
                                .map(|e| e.to_string()),
                            },
                            _ => None,
                        };
                        if let Some(m) = spend_refusal {
                            consecutive_empty_turns = 0;
                            let assistant = AgentMessage::Assistant(assistant_msg.clone());
                            let _ = events
                                .send(AgentEvent::MessageStart {
                                    message: assistant.clone(),
                                })
                                .await;
                            messages.push(assistant.clone());
                            let _ = events
                                .send(AgentEvent::MessageEnd { message: assistant })
                                .await;
                            for tc in assistant_msg.content.iter().filter_map(|c| match c {
                                ContentBlock::ToolCall(tc) => Some(tc),
                                _ => None,
                            }) {
                                let content = format!(
                                    "tool call `{}` not executed: the model call that requested it \
                                     could not be metered under the session's spend ceiling",
                                    tc.name
                                );
                                let _ = events
                                    .send(AgentEvent::ToolCallCompleted {
                                        tool_call_id: tc.id.clone(),
                                        content: content.clone(),
                                        is_error: true,
                                    })
                                    .await;
                                messages.push(AgentMessage::ToolResult {
                                    call_id: tc.id.clone(),
                                    content,
                                    is_error: true,
                                });
                            }
                            let _ = events.send(AgentEvent::Error { message: m.clone() }).await;
                            terminate_autonomous_error_if_active(&events, &mut mode, m).await;
                            let elapsed_ms = started_at.map(|t| t.elapsed().as_millis() as u64);
                            let _ = events
                                .send(AgentEvent::Done {
                                    stop_reason: StopReason::Error,
                                    turn_count,
                                    usage: aggregated_usage.take(),
                                    elapsed_ms,
                                    command_receipts: std::mem::take(pending_tickets),
                                })
                                .await;
                            started_at = None;
                            turn_count = 0;
                            tool_history.clear();
                            last_stop_reason = None;
                            let salvaged = salvage_queued_driver_inputs(&mut queue);
                            for input in salvaged.into_iter().chain(buffered) {
                                queue.push_back(Action::External(input));
                            }
                            continue;
                        }
                        if let Some(u) = assistant_msg.usage {
                            aggregated_usage = Some(match aggregated_usage {
                                Some(prev) => prev + u,
                                None => u,
                            });
                            // mu-wsgx: re-anchor the trigger predictor
                            // on this call's exact prompt total. None
                            // when the provider's accounting convention
                            // is unknown AND cache buckets make the
                            // total ambiguous — then the previous
                            // anchor (or fallback) stays in force.
                            if let Some(total) =
                                provider.capabilities().usage_semantics.prompt_total(&u)
                            {
                                feedback_anchor = Some(FeedbackAnchor {
                                    actual_prompt_total: total,
                                    rope_estimate: rope_estimate_sent,
                                });
                            }
                        }
                        // mu-rb4u: a codex/gpt-5.5 reasoning-only
                        // completion arrives as an actionless turn (no tool
                        // call, no text). plan_post_invoke_llm would route
                        // it to MaybeFinish, ending the ask and forcing the
                        // operator to type "continue". Treat it as a
                        // transient hiccup: drop the empty turn (don't
                        // pollute history) and re-invoke — bounded by
                        // MAX_EMPTY_TURN_RETRIES, backstopped by max_turns.
                        // Skipped when a buffered UserMessage is waiting:
                        // that's the operator's own next ask; let it run.
                        // Also skipped on a safety-classifier refusal: its
                        // normal body shape IS an actionless turn (empty
                        // content, only stop_details), and re-invoking would
                        // resend the refused conversation to the classifier
                        // up to MAX_EMPTY_TURN_RETRIES times. A refusal is a
                        // terminal verdict, not a transient hiccup — let it
                        // fall through and end the ask with its own stop
                        // reason. PauseTurn likewise: until real turn
                        // continuation exists, a paused ask ends under its
                        // own label per the StopReason::PauseTurn contract,
                        // rather than being blindly re-invoked here.
                        // (mu-provider-drift-2026q3-y43la)
                        if is_actionless_turn(&assistant_msg)
                            && !matches!(
                                assistant_msg.stop_reason,
                                StopReason::Refusal | StopReason::PauseTurn
                            )
                            && buffered.is_empty()
                            && consecutive_empty_turns < MAX_EMPTY_TURN_RETRIES
                        {
                            consecutive_empty_turns += 1;
                            let _ = events
                                .send(AgentEvent::Callout {
                                    category: "warning".to_owned(),
                                    title: "empty model turn — auto-continuing".to_owned(),
                                    body: serde_json::json!({
                                        "provider": provider.provider_label(),
                                        "stop_reason": format!("{:?}", assistant_msg.stop_reason),
                                        "attempt": consecutive_empty_turns,
                                        "max_attempts": MAX_EMPTY_TURN_RETRIES,
                                        "reason": "model returned no tool call and no text; \
                                                   re-invoking instead of ending the ask",
                                    }),
                                    theme: Some("warning".to_owned()),
                                    context_refs: vec!["bead:mu-rb4u".to_owned()],
                                })
                                .await;
                            queue.push_back(Action::InvokeLlm);
                        } else {
                            // Only the true budget-exhaustion case is a
                            // give-up worth surfacing. An actionless turn
                            // with a buffered UM waiting isn't exhaustion —
                            // we end the ask precisely so the operator's
                            // queued message runs next; no callout needed.
                            if is_actionless_turn(&assistant_msg)
                                && consecutive_empty_turns >= MAX_EMPTY_TURN_RETRIES
                            {
                                let _ = events
                                    .send(AgentEvent::Callout {
                                        category: "warning".to_owned(),
                                        title: "empty model turns persisted — ending ask"
                                            .to_owned(),
                                        body: serde_json::json!({
                                            "provider": provider.provider_label(),
                                            "consecutive_empty_turns": consecutive_empty_turns,
                                            "max_attempts": MAX_EMPTY_TURN_RETRIES,
                                        }),
                                        theme: Some("warning".to_owned()),
                                        context_refs: vec!["bead:mu-rb4u".to_owned()],
                                    })
                                    .await;
                            }
                            consecutive_empty_turns = 0;
                            // mu-frvot: an answer given on the answer turn
                            // ends the ask under the cap's own label, so
                            // receipts and transcripts still show the budget
                            // was the limit — the difference is that a reply
                            // exists.
                            last_stop_reason = Some(
                                if final_answer_turn
                                    && assistant_msg.stop_reason == StopReason::EndTurn
                                {
                                    StopReason::IterationCap
                                } else {
                                    assistant_msg.stop_reason
                                },
                            );
                            let assistant = AgentMessage::Assistant(assistant_msg.clone());
                            let _ = events
                                .send(AgentEvent::MessageStart {
                                    message: assistant.clone(),
                                })
                                .await;
                            messages.push(assistant.clone());
                            let _ = events
                                .send(AgentEvent::MessageEnd { message: assistant })
                                .await;

                            let arrival_unix_ms = {
                                use std::time::{SystemTime, UNIX_EPOCH};
                                SystemTime::now()
                                    .duration_since(UNIX_EPOCH)
                                    .map(|d| d.as_millis() as u64)
                                    .unwrap_or(0)
                            };
                            let plan =
                                plan_post_invoke_llm(&assistant_msg, buffered, arrival_unix_ms);
                            if plan.emit_turn_end {
                                let _ = events.send(AgentEvent::TurnEnd).await;
                            }
                            for action in plan.actions {
                                queue.push_back(action);
                            }
                        }
                    }
                    Err(Outcome::OutstandingCancelled { reason }) => {
                        // mu-048: every request this call dispatched ran
                        // without reporting usage — unknown money; the meter
                        // fails closed, durably.
                        if let Some(meter) = spend_meter.as_mut().filter(|_| invoke_dispatched > 0)
                        {
                            meter.mark_unaccounted(invoke_dispatched);
                            let _ = events
                                .send(AgentEvent::SpendUnaccounted {
                                    calls: invoke_dispatched,
                                })
                                .await;
                        }
                        let _ = events
                            .send(AgentEvent::Callout {
                                category: "info".into(),
                                title: "outstanding call cancelled".into(),
                                body: serde_json::json!({ "reason": reason }),
                                theme: Some("info".into()),
                                context_refs: vec!["spec:mu-035".into()],
                            })
                            .await;
                        let elapsed_ms = started_at.map(|t| t.elapsed().as_millis() as u64);
                        let _ = events
                            .send(AgentEvent::Done {
                                stop_reason: StopReason::Aborted,
                                turn_count,
                                usage: aggregated_usage.take(),
                                elapsed_ms,
                                command_receipts: std::mem::take(pending_tickets),
                            })
                            .await;
                        started_at = None;
                        turn_count = 0;
                        tool_history.clear();
                        last_stop_reason = None;
                        // mu-htbz0: the narrow-cancel aborts the ASK, not the
                        // inputs that arrived while it streamed. Salvage
                        // driver inputs an earlier round already queued, then
                        // this stream's drained vec, so they start the next
                        // ask instead of vanishing.
                        let salvaged = salvage_queued_driver_inputs(&mut queue);
                        for input in salvaged.into_iter().chain(invoke_buffered) {
                            queue.push_back(Action::External(input));
                        }
                        continue;
                    }
                    Err(Outcome::UsageLimit {
                        limit,
                        output_seen,
                        accepted,
                    }) => {
                        // mu-049: the lane's subscription cap. Recorded
                        // first (the durable count of caps per lane), then
                        // answered by the next unused fallback route: the
                        // switch is the ordinary `SwitchProvider` (queued
                        // ahead so it applies before anything else), the
                        // call is re-issued behind it, and the inputs this
                        // call drained ride into the retry. No route left,
                        // or output already streamed for this call (a
                        // re-issue would repeat it): the cap ends the ask
                        // as an error, as before.
                        let _ = events
                            .send(AgentEvent::ProviderUsageLimit {
                                provider_kind: Arc::from(current_provider_kind.as_ref()),
                                model: Arc::from(current_model.as_ref()),
                                plan_type: limit.plan_type.clone(),
                                resets_in_seconds: limit.resets_in_seconds,
                            })
                            .await;
                        // mu-048 under a ceiling: an in-stream cap came from
                        // an ACCEPTED request that returned no usage —
                        // unknown money, the meter fails closed like any
                        // other dispatch that did (and a fallback would be
                        // refused at preflight anyway). A request-time cap
                        // is a rejection the server stated: not a bill.
                        if accepted {
                            if let Some(meter) =
                                spend_meter.as_mut().filter(|_| invoke_dispatched > 0)
                            {
                                meter.mark_unaccounted(invoke_dispatched);
                                let _ = events
                                    .send(AgentEvent::SpendUnaccounted {
                                        calls: invoke_dispatched,
                                    })
                                    .await;
                            }
                        }
                        let meter_locked = spend_meter
                            .as_ref()
                            .is_some_and(|m| m.unaccounted_calls() > 0);
                        // the route in force has capped: it joins the set, and
                        // the next rank after it (wrapping) that has not
                        // capped takes over
                        let here = (
                            Arc::<str>::from(current_provider_kind.as_ref()),
                            Arc::<str>::from(current_model.as_ref()),
                        );
                        if !capped_routes.contains(&here) {
                            capped_routes.push(here.clone());
                        }
                        // the next rank that has neither capped nor failed to
                        // build, built now: one that fails is set aside FOR
                        // THIS WALK with its reason (said in the switch notice
                        // or the stop) and the walk moves on — the next cap
                        // tries it again, in case its credentials were fixed
                        let mut unbuildable_routes: Vec<(Arc<str>, Arc<str>)> = Vec::new();
                        let mut unbuildable_why: Vec<String> = Vec::new();
                        let mut next_route: Option<(FallbackRoute, Arc<dyn Provider>)> = None;
                        if !(output_seen || meter_locked) {
                            loop {
                                let skip: Vec<(Arc<str>, Arc<str>)> = capped_routes
                                    .iter()
                                    .chain(unbuildable_routes.iter())
                                    .cloned()
                                    .collect();
                                let Some(r) = next_uncapped_route(&fallback_routes, &here, &skip)
                                else {
                                    break;
                                };
                                match (r.build)() {
                                    Ok(p) => {
                                        next_route = Some((r, p));
                                        break;
                                    }
                                    Err(e) => {
                                        unbuildable_why.push(format!(
                                            "{}/{} (could not be built at the switch: {e})",
                                            r.provider_kind, r.model
                                        ));
                                        unbuildable_routes
                                            .push((r.provider_kind.clone(), r.model.clone()));
                                    }
                                }
                            }
                        }
                        if let Some((route, built)) = next_route {
                            let resets = match limit.resets_in_seconds {
                                Some(s) => {
                                    format!("resets in ~{}h{:02}m", s / 3600, (s % 3600) / 60)
                                }
                                None => "reset time not reported".to_owned(),
                            };
                            let _ = events
                                .send(AgentEvent::Callout {
                                    category: "fallback".to_owned(),
                                    title: "usage limit — continuing on the fallback route".to_owned(),
                                    body: serde_json::json!({
                                        "capped_provider_kind": current_provider_kind.as_ref(),
                                        "capped_model": current_model.as_ref(),
                                        "plan_type": limit.plan_type,
                                        "resets_in_seconds": limit.resets_in_seconds,
                                        "provider_kind": route.provider_kind.as_ref(),
                                        "model": route.model.as_ref(),
                                        "summary": format!(
                                            "usage limit on {}/{} (plan {}, {resets}) — continuing on {}/{}{}",
                                            current_provider_kind,
                                            current_model,
                                            limit.plan_type.as_deref().unwrap_or("unknown"),
                                            route.provider_kind,
                                            route.model,
                                            if unbuildable_why.is_empty() {
                                                String::new()
                                            } else {
                                                format!(" (skipped: {})", unbuildable_why.join("; "))
                                            },
                                        ),
                                        "skipped": unbuildable_why,
                                        "routes_left": fallback_routes
                                            .iter()
                                            .filter(|r| {
                                                let k = (r.provider_kind.clone(), r.model.clone());
                                                k != (route.provider_kind.clone(), route.model.clone())
                                                    && !capped_routes.contains(&k)
                                                    && !unbuildable_routes.contains(&k)
                                            })
                                            .count(),
                                    }),
                                    theme: Some("warning".to_owned()),
                                    context_refs: vec!["spec:mu-049".to_owned()],
                                })
                                .await;
                            carried_buffered = invoke_buffered;
                            queue.push_front(Action::InvokeLlm);
                            queue.push_front(Action::External(AgentInput::SwitchProvider {
                                provider: built,
                                provider_kind: route.provider_kind,
                                model: route.model,
                                max_output_tokens: route.max_output_tokens,
                                context_soft_limit: route.context_soft_limit,
                                context_hard_limit: route.context_hard_limit,
                            }));
                            continue;
                        }
                        // the role ran dry: say so, and which models capped,
                        // so the caller reads an empty account, not a fault
                        let m = match (&config.fallback_role, output_seen || meter_locked) {
                            (Some(role), false) => {
                                let capped = capped_routes
                                    .iter()
                                    .map(|(k, m)| format!("{k}/{m}"))
                                    .collect::<Vec<_>>()
                                    .join(", ");
                                let mut m = format!(
                                    "{} — no model left in role {role}: out of tokens: {capped}",
                                    limit.message
                                );
                                let not_runnable: Vec<String> = config
                                    .fallback_unrunnable
                                    .iter()
                                    .map(|u| u.to_string())
                                    .chain(unbuildable_why.iter().cloned())
                                    .collect();
                                if !not_runnable.is_empty() {
                                    m.push_str(&format!(
                                        "; not runnable in a mu session: {}",
                                        not_runnable.join(", ")
                                    ));
                                }
                                m
                            }
                            _ => limit.message,
                        };
                        let _ = events.send(AgentEvent::Error { message: m.clone() }).await;
                        terminate_autonomous_error_if_active(&events, &mut mode, m.clone()).await;
                        let elapsed_ms = started_at.map(|t| t.elapsed().as_millis() as u64);
                        let _ = events
                            .send(AgentEvent::Done {
                                stop_reason: StopReason::Error,
                                turn_count,
                                usage: aggregated_usage.take(),
                                elapsed_ms,
                                command_receipts: std::mem::take(pending_tickets),
                            })
                            .await;
                        started_at = None;
                        turn_count = 0;
                        tool_history.clear();
                        last_stop_reason = None;
                        let salvaged = salvage_queued_driver_inputs(&mut queue);
                        for input in salvaged.into_iter().chain(invoke_buffered) {
                            queue.push_back(Action::External(input));
                        }
                        continue;
                    }
                    Err(Outcome::Error(m)) => {
                        // mu-048: every request this call dispatched (a
                        // stream that errored, stalled or ended without its
                        // usage frame — or a `stream()` error, which can
                        // follow the server accepting the request) is
                        // unknown money; the meter fails closed, durably.
                        if let Some(meter) = spend_meter.as_mut().filter(|_| invoke_dispatched > 0)
                        {
                            meter.mark_unaccounted(invoke_dispatched);
                            let _ = events
                                .send(AgentEvent::SpendUnaccounted {
                                    calls: invoke_dispatched,
                                })
                                .await;
                        }
                        let _ = events.send(AgentEvent::Error { message: m.clone() }).await;
                        terminate_autonomous_error_if_active(&events, &mut mode, m.clone()).await;
                        let elapsed_ms = started_at.map(|t| t.elapsed().as_millis() as u64);
                        let _ = events
                            .send(AgentEvent::Done {
                                stop_reason: StopReason::Error,
                                turn_count,
                                usage: aggregated_usage.take(),
                                elapsed_ms,
                                command_receipts: std::mem::take(pending_tickets),
                            })
                            .await;
                        started_at = None;
                        turn_count = 0;
                        tool_history.clear();
                        last_stop_reason = None;
                        // mu-htbz0: same preservation as the narrow-cancel arm
                        // — a stream error ends the ask, not the operator's
                        // buffered inputs (queued earlier rounds included).
                        let salvaged = salvage_queued_driver_inputs(&mut queue);
                        for input in salvaged.into_iter().chain(invoke_buffered) {
                            queue.push_back(Action::External(input));
                        }
                        continue;
                    }
                    Err(outcome) => {
                        // mu-048: a full Cancel mid-dispatch ends the session,
                        // but the dispatched request may have been billed —
                        // the durable marker is what locks a resume.
                        if let Some(meter) = spend_meter.as_mut().filter(|_| invoke_dispatched > 0)
                        {
                            meter.mark_unaccounted(invoke_dispatched);
                            let _ = events
                                .send(AgentEvent::SpendUnaccounted {
                                    calls: invoke_dispatched,
                                })
                                .await;
                        }
                        return outcome;
                    }
                }
            }
            Action::ExecuteTools(calls) => {
                match handle_execute_tools(
                    &tools,
                    calls,
                    &mut input_rx,
                    &events,
                    &mut tool_history,
                    &pending_approvals,
                    config.approval,
                    &capability,
                    config
                        .discover_hints
                        .as_ref()
                        .is_some_and(|h| h.live.enabled()),
                )
                .await
                {
                    Ok(ExecuteToolsExit::Completed {
                        tool_messages,
                        buffered,
                        all_ends_turn,
                        guard_refused,
                    }) => {
                        if let RunMode::Autonomous {
                            tool_calls_consumed,
                            ..
                        } = &mut mode
                        {
                            *tool_calls_consumed =
                                tool_calls_consumed.saturating_add(tool_messages.len() as u32);
                        }
                        for r in tool_messages {
                            messages.push(r);
                        }
                        let _ = events.send(AgentEvent::TurnEnd).await;
                        // mu-ucjhg: guard-refusal floor. The retry/loop
                        // guards refuse per call and a refusal is an ordinary
                        // error tool result, so a model that keeps issuing
                        // calls the guards refuse — the same call verbatim,
                        // or a never-retry tool's run of varied failing calls
                        // — pays a model round trip per refusal and nothing
                        // ends the ask. Count rounds in which EVERY call was
                        // guard-refused; a round with any call the guards let
                        // through resets the count.
                        consecutive_guard_refused_rounds = match guard_refused {
                            Some(_) => consecutive_guard_refused_rounds.saturating_add(1),
                            None => 0,
                        };
                        if let Some(last_refusal) = guard_refused.filter(|_| {
                            config.max_guard_refusals > 0
                                && consecutive_guard_refused_rounds >= config.max_guard_refusals
                        }) {
                            // mu-c9b2l: "a runtime guard", not "the
                            // retry/loop guard" — cut-off calls count toward
                            // this budget too, and the last refusal names
                            // which guard held.
                            let message = format!(
                                "the runtime stopped this session: every tool call in the \
                                 last {n} consecutive turns was refused by a runtime \
                                 guard ([session].max_guard_refusals = {budget}); last \
                                 refusal: {last_refusal}",
                                n = consecutive_guard_refused_rounds,
                                budget = config.max_guard_refusals,
                            );
                            let _ = events
                                .send(AgentEvent::Callout {
                                    category: "error".to_owned(),
                                    title: "guard refusal budget exhausted".to_owned(),
                                    body: serde_json::json!({
                                        "consecutive_refused_rounds": consecutive_guard_refused_rounds,
                                        "max_guard_refusals": config.max_guard_refusals,
                                        "last_refusal": last_refusal,
                                    }),
                                    theme: Some("error".to_owned()),
                                    context_refs: vec!["bead:mu-ucjhg".to_owned()],
                                })
                                .await;
                            // One final runtime message, in the conversation
                            // and (via the forwarder) the event log, so a later
                            // ask on this session and a reader of the log see
                            // why the ask ended rather than a bare error.
                            let stop_msg = AgentMessage::User {
                                content: message.clone(),
                            };
                            let _ = events
                                .send(AgentEvent::MessageStart {
                                    message: stop_msg.clone(),
                                })
                                .await;
                            messages.push(stop_msg.clone());
                            let _ = events
                                .send(AgentEvent::MessageEnd { message: stop_msg })
                                .await;
                            // Then end the ask the way a stream error does:
                            // Error + Done(Error), so `mu ask` prints the
                            // reason and exits non-zero and the ask's receipt
                            // is a CommandFailed.
                            let _ = events
                                .send(AgentEvent::Error {
                                    message: message.clone(),
                                })
                                .await;
                            terminate_autonomous_error_if_active(&events, &mut mode, message).await;
                            let elapsed_ms = started_at.map(|t| t.elapsed().as_millis() as u64);
                            let _ = events
                                .send(AgentEvent::Done {
                                    stop_reason: StopReason::Error,
                                    turn_count,
                                    usage: aggregated_usage.take(),
                                    elapsed_ms,
                                    command_receipts: std::mem::take(pending_tickets),
                                })
                                .await;
                            started_at = None;
                            turn_count = 0;
                            tool_history.clear();
                            last_stop_reason = None;
                            consecutive_guard_refused_rounds = 0;
                            // Inputs that arrived during the round start the
                            // next ask instead of vanishing with this one.
                            let salvaged = salvage_queued_driver_inputs(&mut queue);
                            for input in salvaged.into_iter().chain(buffered) {
                                queue.push_back(Action::External(input));
                            }
                            continue;
                        }
                        // mu-roz1e: a turn-boundary interjection (a buffered
                        // UserMessage/WatchCompleted/etc. that arrived between
                        // tool-call iterations during this active response) is
                        // injected into the current ask's context so the model
                        // sees it on the next iteration — the operator steers
                        // mid-flight instead of the agent having already gone
                        // down the wrong path.
                        let arrival_unix_ms = {
                            use std::time::{SystemTime, UNIX_EPOCH};
                            SystemTime::now()
                                .duration_since(UNIX_EPOCH)
                                .map(|d| d.as_millis() as u64)
                                .unwrap_or(0)
                        };
                        for action in
                            plan_post_execute_tools(buffered, all_ends_turn, arrival_unix_ms)
                        {
                            queue.push_back(action);
                        }
                    }
                    Ok(ExecuteToolsExit::OutstandingCancelled {
                        reason,
                        tool_messages,
                        buffered,
                    }) => {
                        // Even though the ask is aborted, keep the conversation
                        // history structurally complete: every assistant
                        // tool_call now has a synthetic is_error ToolResult.
                        // Otherwise the next OpenAI/Codex request is an invalid
                        // continuation ("No tool output found for function call").
                        for r in tool_messages {
                            messages.push(r);
                        }
                        let _ = events
                            .send(AgentEvent::Callout {
                                category: "info".into(),
                                title: "outstanding call cancelled".into(),
                                body: serde_json::json!({ "reason": reason }),
                                theme: Some("info".into()),
                                context_refs: vec!["spec:mu-035".into()],
                            })
                            .await;
                        let elapsed_ms = started_at.map(|t| t.elapsed().as_millis() as u64);
                        let _ = events
                            .send(AgentEvent::Done {
                                stop_reason: StopReason::Aborted,
                                turn_count,
                                usage: aggregated_usage.take(),
                                elapsed_ms,
                                command_receipts: std::mem::take(pending_tickets),
                            })
                            .await;
                        started_at = None;
                        turn_count = 0;
                        tool_history.clear();
                        last_stop_reason = None;
                        // mu-htbz0: the narrow-cancel aborts the ASK, not the
                        // inputs that arrived while tools ran. Salvage driver
                        // inputs an earlier round already queued (e.g. an
                        // Interject planned from the preceding stream), then
                        // this stage's drained vec, so they start the next ask
                        // instead of vanishing.
                        let salvaged = salvage_queued_driver_inputs(&mut queue);
                        for input in salvaged.into_iter().chain(buffered) {
                            queue.push_back(Action::External(input));
                        }
                        continue;
                    }
                    Ok(ExecuteToolsExit::Cancelled { tool_messages }) => {
                        for r in tool_messages {
                            messages.push(r);
                        }
                        return Outcome::Cancelled;
                    }
                    Err(outcome) => {
                        if let Outcome::Error(ref m) = outcome {
                            let _ = events.send(AgentEvent::Error { message: m.clone() }).await;
                            terminate_autonomous_error_if_active(&events, &mut mode, m.clone())
                                .await;
                        }
                        return outcome;
                    }
                }
            }
            Action::MaybeFinish => {
                while let Ok(input) = input_rx.try_recv() {
                    match input {
                        AgentInput::Cancel => return Outcome::Cancelled,
                        AgentInput::CancelOutstanding { .. } => {}
                        AgentInput::ClearContext { reason } => {
                            // mu-lzkv6: same reset as the idle-drain arm.
                            apply_context_clear(&mut messages, &mut tool_history);
                            compaction_baseline = None;
                            feedback_anchor = None;
                            context_epoch += 1;
                            let _ = events.send(AgentEvent::ContextCleared { reason }).await;
                        }
                        AgentInput::SwitchProvider {
                            provider: new,
                            provider_kind: new_kind,
                            model: new_model,
                            max_output_tokens: new_max_output,
                            context_soft_limit: new_soft,
                            context_hard_limit: new_hard,
                        } => {
                            let old_kind: Arc<str> = Arc::from(current_provider_kind.as_ref());
                            let old_model: Arc<str> = Arc::from(current_model.as_ref());
                            provider = new;
                            current_provider_kind = new_kind.clone();
                            current_model = new_model.clone();
                            current_max_output_tokens = new_max_output;
                            current_context_hard_limit = nonzero_usize(new_hard);
                            // mu-ub6q: store the new soft limit in the
                            // same handler that sets the reservation (see
                            // the sibling switch paths above).
                            live_context_soft_limit.store(new_soft, Ordering::Relaxed);
                            // mu-wsgx: the old provider's actuals don't
                            // transfer (different tokenizer + accounting).
                            feedback_anchor = None;
                            let _ = events
                                .send(AgentEvent::ProviderSwitched {
                                    old_provider_kind: old_kind,
                                    old_model,
                                    new_provider_kind: new_kind,
                                    new_model,
                                    // mu-rf9x: re-register the accounting
                                    // convention for the provider now in force.
                                    usage_semantics: provider.capabilities().usage_semantics,
                                    // mu-049: the limits now in force, so the durable log (and
                                    // its status projections) follows every switch, not only
                                    // `set_route` — a fallback switch made here included
                                    max_output_tokens: new_max_output,
                                    // the soft limit IN FORCE: the route's, or — unknown —
                                    // what the compaction trigger falls back to
                                    context_soft_limit: effective_soft_limit(
                                        new_soft,
                                        config.compaction_threshold,
                                    ),
                                    context_hard_limit: new_hard,
                                })
                                .await;
                        }
                        AgentInput::UserMessage(..)
                        | AgentInput::StartAutonomous { .. }
                        | AgentInput::ScheduleWakeup { .. }
                        | AgentInput::WatchCompleted { .. }
                        | AgentInput::DialogueMessage { .. }
                        | AgentInput::MailboxMessage { .. } => {
                            queue.push_back(Action::External(input));
                        }
                    }
                }

                if let RunMode::Autonomous { .. } = &mode {
                    // Autonomous lifecycle belongs to the just-finished
                    // provider turn, not to the absence of queued input. A
                    // follow-up UserMessage/WatchCompleted/etc. may be
                    // buffered while the stream is in flight; it must not
                    // hide the iteration completion (and possible terminal
                    // Done/receipt) from observers. Process the lifecycle
                    // first, then let any queued external input run.
                    let (
                        current_iteration,
                        current_options,
                        current_started_at,
                        current_tool_calls,
                    ) = match &mode {
                        RunMode::Autonomous {
                            iteration,
                            options,
                            started_at,
                            tool_calls_consumed,
                            ..
                        } => (
                            *iteration,
                            options.clone(),
                            *started_at,
                            *tool_calls_consumed,
                        ),
                        _ => unreachable!(),
                    };

                    let last_assistant_text = messages.iter().rev().find_map(|m| match m {
                        AgentMessage::Assistant(am) => {
                            let mut t = String::new();
                            for b in &am.content {
                                if let ContentBlock::Text { text } = b {
                                    t.push_str(text);
                                }
                            }
                            if t.is_empty() {
                                None
                            } else {
                                Some(t)
                            }
                        }
                        _ => None,
                    });
                    let goal_status = last_assistant_text.as_deref().and_then(extract_goal_status);

                    let (satisfied, reason) = goal_status
                        .clone()
                        .unwrap_or_else(|| (false, "no goal_status marker; continuing".to_owned()));
                    let _ = events
                        .send(AgentEvent::Callout {
                            category: "goal_status".to_owned(),
                            title: format!("iteration {current_iteration} goal-check"),
                            body: serde_json::json!({
                                "satisfied": satisfied,
                                "reason": reason,
                            }),
                            theme: Some("info".to_owned()),
                            context_refs: vec!["spec:mu-036".to_owned()],
                        })
                        .await;

                    let (cap_max_iter, cap_max_wall, cap_max_tools) = {
                        let cap = capability.lock().ok();
                        match cap.as_ref().map(|c| c.autonomy.clone()) {
                            Some(AutonomyCapability::Allowed {
                                max_iterations,
                                max_wall_clock_ms,
                                max_total_tool_calls_in_autonomy,
                                ..
                            }) => (
                                max_iterations,
                                max_wall_clock_ms,
                                max_total_tool_calls_in_autonomy,
                            ),
                            _ => (0, 0, 0),
                        }
                    };
                    let effective_max_iter = current_options
                        .max_iterations
                        .map(|o| o.min(cap_max_iter))
                        .unwrap_or(cap_max_iter);

                    let elapsed_ms_total = current_started_at.elapsed().as_millis() as u64;

                    let terminal_reason: Option<AutonomousTerminationReason> = if satisfied {
                        Some(AutonomousTerminationReason::GoalMet {
                            detail: reason.clone(),
                        })
                    } else if current_iteration >= effective_max_iter {
                        Some(AutonomousTerminationReason::IterationCap)
                    } else if elapsed_ms_total >= cap_max_wall {
                        Some(AutonomousTerminationReason::WallClockExpired)
                    } else if current_tool_calls >= cap_max_tools {
                        Some(AutonomousTerminationReason::ToolCallCapExhausted)
                    } else {
                        None
                    };

                    // A queued schedule_wakeup owns a non-terminal
                    // iteration's completion and the N -> N+1 transition:
                    // its handler emits Completed, parks, re-checks bounds,
                    // and starts the resumed iteration. Any terminal reason
                    // wins — a run whose goal is met or whose bounds are
                    // exhausted must terminate now rather than sleeping and
                    // reviving solely because a wake request was buffered near
                    // the end of its final provider stream.
                    if terminal_reason.is_none() && queued_schedule_wakeup(&queue) {
                        continue;
                    }

                    let outcome = if satisfied {
                        AutonomousIterationOutcome::GoalMet {
                            detail: reason.clone(),
                        }
                    } else {
                        AutonomousIterationOutcome::Continue
                    };
                    let _ = events
                        .send(AgentEvent::AutonomousIterationCompleted {
                            iteration: current_iteration,
                            outcome: outcome.clone(),
                        })
                        .await;

                    if let Some(reason_term) = terminal_reason {
                        let _ = events
                            .send(AgentEvent::AutonomousTerminated {
                                reason: reason_term,
                            })
                            .await;
                        mode = RunMode::Idle;
                        let elapsed_ms = started_at.map(|t| t.elapsed().as_millis() as u64);
                        let stop_reason = last_stop_reason.take().unwrap_or(StopReason::EndTurn);
                        let _ = events
                            .send(AgentEvent::Done {
                                stop_reason,
                                turn_count,
                                usage: aggregated_usage.take(),
                                elapsed_ms,
                                command_receipts: std::mem::take(pending_tickets),
                            })
                            .await;
                        started_at = None;
                        turn_count = 0;
                        tool_history.clear();
                        continue;
                    }

                    let next_iter = current_iteration.saturating_add(1);
                    if let RunMode::Autonomous { iteration, .. } = &mut mode {
                        *iteration = next_iter;
                    }

                    if queued_external_drives_model(&queue) {
                        queue.push_back(Action::StartAutonomousIteration {
                            iteration: next_iter,
                            motivation: "external input".to_owned(),
                            inject_message: false,
                        });
                        continue;
                    }

                    let motivation = format!("iteration {next_iter}: continue toward the goal");
                    queue.push_back(Action::StartAutonomousIteration {
                        iteration: next_iter,
                        motivation,
                        inject_message: true,
                    });
                    continue;
                }

                // Idle mode: the ask that queued this MaybeFinish is
                // complete — emit its Done terminus NOW, even when
                // follow-up input is already queued. (mu-wf5w: the old
                // early-`continue` on a non-empty queue suppressed the
                // terminus — see plan_post_invoke_llm.) The queued
                // follow-up then starts a FRESH ask on the next queue
                // pass: per-ask state is reset here, so its Done
                // reports its own turn_count / usage / elapsed.
                let elapsed_ms = started_at.map(|t| t.elapsed().as_millis() as u64);
                let stop_reason = last_stop_reason.take().unwrap_or(StopReason::EndTurn);
                let _ = events
                    .send(AgentEvent::Done {
                        stop_reason,
                        turn_count,
                        usage: aggregated_usage.take(),
                        elapsed_ms,
                        command_receipts: std::mem::take(pending_tickets),
                    })
                    .await;
                started_at = None;
                turn_count = 0;
                tool_history.clear();
            }
        }
    }

    tool_history.clear();
    Outcome::Done(StopReason::EndTurn)
}

/// Count the number of User, Assistant, and ToolResult messages
/// in a slice. Used by the ContextAssembly emit path (mu-032) to
/// summarize the prompt being sent to the provider.
fn count_message_roles(messages: &[AgentMessage]) -> (u32, u32, u32) {
    let mut u = 0u32;
    let mut a = 0u32;
    let mut t = 0u32;
    for m in messages {
        match m {
            AgentMessage::User { .. } => u += 1,
            AgentMessage::Assistant(_) => a += 1,
            AgentMessage::ToolResult { .. } => t += 1,
        }
    }
    (u, a, t)
}

/// mu-036 Phase B: parse the model's iteration-end assistant text for
/// a `goal_status` self-report (SelfReport `GoalCheckMethod`).
///
/// Two accepted shapes (in order of precedence):
/// 1. An embedded JSON object containing `"goal_status"` with a
///    `{satisfied: bool, reason: string}` body.
/// 2. The terse marker substrings `goal_status:satisfied` /
///    `goal_status:not_satisfied` (case-sensitive) — fallback for
///    models / FauxProvider scripts that don't emit JSON.
///
/// Returns `None` when no marker is found (loop continues).
pub(crate) fn extract_goal_status(text: &str) -> Option<(bool, String)> {
    if let Some(idx) = text.find('{') {
        for end in (idx + 1..=text.len()).rev() {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text[idx..end]) {
                if let Some(gs) = v.get("goal_status") {
                    let satisfied = gs.get("satisfied").and_then(|b| b.as_bool());
                    let reason = gs
                        .get("reason")
                        .and_then(|r| r.as_str())
                        .unwrap_or("")
                        .to_owned();
                    if let Some(s) = satisfied {
                        return Some((s, reason));
                    }
                }
                break;
            }
        }
    }
    if text.contains("goal_status:satisfied") {
        return Some((true, "marker: goal_status:satisfied".to_owned()));
    }
    if text.contains("goal_status:not_satisfied") {
        return Some((false, "marker: goal_status:not_satisfied".to_owned()));
    }
    None
}

/// mu-c4cz: append wall-clock time and session elapsed to the system
/// prompt so the model knows when it is and how long it's been running.
fn build_effective_system_prompt(
    base: Option<&str>,
    session_started_at: &Instant,
) -> Option<String> {
    use std::time::SystemTime;
    let now = SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs();
    let hours = (secs / 3600) % 24;
    let mins = (secs / 60) % 60;
    let elapsed = session_started_at.elapsed();
    let elapsed_mins = elapsed.as_secs() / 60;

    let time_line = format!(
        "\n\nCurrent time: {:02}:{:02} UTC. Session has been running for {} minute{}.",
        hours,
        mins,
        elapsed_mins,
        if elapsed_mins == 1 { "" } else { "s" },
    );

    match base {
        Some(s) => Some(format!("{s}{time_line}")),
        None => Some(time_line.trim_start().to_string()),
    }
}

#[cfg(test)]
#[allow(clippy::all)]
mod tests;
