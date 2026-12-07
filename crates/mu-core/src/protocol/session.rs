//! Session-lifecycle wire types: create / ask / cancel / close / stats,
//! plus the mu-038 projection queries (`session.list`, `session.events`),
//! mu-035 `session.cancel_outstanding`, mu-031 `session.delegate`, and
//! mu-029 `session.respond_to_input_required`.
//!
//! This is the bulk of the JSON-RPC surface — most things a frontend
//! says to the daemon route through one of these types.
//!
//! Extracted from `protocol.rs` per mu-6a8 phase 5 (2026-05-18); re-exported
//! by `protocol::*` so external callers see no API change.

use serde::{Deserialize, Serialize};

use super::{ApprovalDecision, ProviderStatusKind};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CreateSessionRequest {
    /// mu-051 P2: which client asks (`mu-solo`, `mu ask`, ...), recorded
    /// on the session's log (`SessionOrigin`) so a fleet listing can tell
    /// sessions apart and hide one-shots. Free text; absent = unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<String>,
    pub provider: ProviderSelector,
    /// Pure-chat intent: deny all tools, including daemon infrastructure added
    /// during session assembly. Omission preserves ordinary launch grants.
    #[serde(default)]
    pub tool_free: bool,
    /// Optional system prompt override. None → daemon default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    /// mu-phl v0 / mu-045: operator's working directory at the time
    /// of session creation. Used by the daemon to scope recall
    /// providers (`agent memory context --cwd ...`, `./CLAUDE.md`
    /// resolution). None → daemon falls back to its own process cwd
    /// (back-compat with pre-mu-phl clients).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<std::path::PathBuf>,
    /// mu-f1a0: prompt-cache TTL tier for providers with tiered
    /// caching (Anthropic: "5m" default / "1h" extended). None → 5m.
    /// Interactive frontends want "1h" — human gaps >5min dominated
    /// cache-write cost on measured sessions (74% of baseline writes
    /// were expiry re-writes); batch and delegated-worker sessions
    /// stay on "5m" (gap-free, the 2x write premium is pure cost).
    /// The daemon's delegate path pins workers to 5m regardless.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_ttl: Option<crate::context::CacheTtl>,
    /// mu-7e21: autonomy grant for this root session. None → the
    /// INV-1 default (`AutonomyCapability::Disallowed`). The grant
    /// flows operator → client → daemon at creation time only; the
    /// model can never widen it (attenuation is intersect-only and no
    /// agent-facing surface writes capability). Granting here also
    /// makes the autonomy tools (`start_autonomous`,
    /// `schedule_wakeup`) appear in the session's tool list — the
    /// tool list stays capability-honest: a session that can't use
    /// the surface doesn't see it; one that can, does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub autonomy: Option<crate::capability::AutonomyCapability>,
    /// mu-n25a: the side-effects CEILING for this root session — the
    /// posture an operator's "read only" binds to. `None` → root default
    /// (unrestricted, Execute-equivalent ceiling; back-compat: nobody is
    /// restricted unless they opt in). `Some(SideEffects::ReadOnly)` =>
    /// every tool whose declared side-effects exceed ReadOnly is refused
    /// at dispatch, with NO per-tool opt-in (write/edit/watch/spawn_worker
    /// all gated). Like `autonomy`, the grant flows operator → client →
    /// daemon at creation time only; the model can never widen it
    /// (attenuation is intersect-only, narrower-wins).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_side_effects: Option<crate::agent::tool::SideEffects>,
    /// mu-779s: cap on assistant-message turns. `None` → use the
    /// provider-aware default (20 for Anthropic, 35 for OpenAI, etc.).
    /// `Some(n)` → cap at `n` turns. `Some(0)` → disable entirely.
    /// Forwarded as `AgentConfig::max_turns` to the agent loop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_turns: Option<u32>,
    /// mu-vcbm: launch-time reasoning-effort default for this session
    /// (e.g. `low` .. `max`, provider-specific vocabulary). Forwarded as
    /// `AgentConfig::effort` to the agent loop, which seeds the session's
    /// standing effort and passes it to `Provider::stream` each turn.
    /// `None` ⇒ the provider's own construction-time default (its
    /// `--thinking` launch value, if any). A live `/effort` change rides
    /// in later on [`AskSessionRequest::effort`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// mu-048: a spend ceiling for this session (`mu ask --max-usd`):
    /// `{ max_usd, lanes }`, validated on the way in (finite, > 0). `None`
    /// → the daemon's `[spend]` default, which is OFF unless the operator
    /// enabled it. The daemon refuses the session when the ceiling cannot
    /// be metered (the lane has no rate card) rather than pretend.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spend_ceiling: Option<crate::spend::SpendCeiling>,
    /// mu-049: the role this session's model was chosen from
    /// (`agent_roles.toml`, resolved by `agent-role`). The daemon arms the
    /// role's ranks as a circular fallback: when the model in force runs
    /// out of tokens the session continues on the next rank. `None` → no
    /// fallback; a cap ends the ask.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// mu-59hmw: named grants for this root session (`mu ask --grant`),
    /// the keys a runner-backed tool's `required_grant` is checked against
    /// at dispatch (spec mu-050). `None` → no grants, the root default:
    /// every grant-gated tool is refused. Like `autonomy`, the grant flows
    /// operator → client → daemon at creation time only; the model can
    /// never widen it (attenuation is intersect-only, so a child holds at
    /// most its parent's grants). Same-name entries with different
    /// policies are refused (`Grant::try_from_iter`). Recorded on the event
    /// log as `GrantsArmed` (audit), never restored from it: a rehydrated
    /// session comes back without them, the fail-closed direction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grants: Option<Vec<crate::capability::Grant>>,
    /// mu-051 P8b: who answers this session's approval prompts (spec §8).
    /// `None` (not declared) → a prompt is denied after the daemon's
    /// `[session] approval_timeout_secs`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approver: Option<Approver>,
    /// mu-051 P8b: with `approver: interactive`, deny a prompt nobody has
    /// answered after this many seconds instead of waiting. `None` → the
    /// daemon's `[session] interactive_deny_after_secs`, absent there too
    /// → wait. Refused with any other approver.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deny_after_secs: Option<u64>,
}

/// mu-051 P8b: the approver a session declares at creation (spec §8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Approver {
    /// Someone is there to answer (mu-solo, mu-tui): a prompt waits for
    /// them, and the session raises an attention event.
    Interactive,
    /// Nobody will answer (`mu ask`, workers, scripts): a tool that needs
    /// approval is refused at once, without a prompt.
    #[serde(rename = "none")]
    Nobody,
}

impl CreateSessionRequest {
    pub const METHOD: &'static str = "create_session";
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CreateSessionResponse {
    pub session_id: String,
    /// mu-049: ranks of the session's role that it CANNOT fall back to
    /// (each `provider/model (why)`), so the caller can say so — a fallback
    /// roster shorter than the role is a degradation, never a silent one.
    /// Empty without a role, or when every rank is armed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fallback_unrunnable: Vec<String>,
}

/// Provider selection at session-create time. Tagged enum so the wire
/// format is `{ "kind": "anthropic_api", "model": "claude-..." }`.
///
/// As of mu-019, `openai_codex` is the canonical name for OAuth-based
/// access to OpenAI via the Codex backend. Earlier protocol drafts
/// used `openai_oauth`; the rename happened when mu started talking
/// to `chatgpt.com/backend-api/codex/responses` directly instead of
/// shelling out to pi.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProviderSelector {
    AnthropicApi {
        model: String,
    },
    AnthropicOauth {
        model: String,
    },
    OpenaiApi {
        model: String,
    },
    OpenaiCodex {
        model: String,
    },
    Openrouter {
        model: String,
    },
    /// Local vLLM/OpenAI-compatible server. Wire kind `"vllm"`.
    /// Endpoint defaults to `http://127.0.0.1:8000`, overridable via
    /// `VLLM_API_BASE`; path overridable via `VLLM_API_PATH`.
    ///
    /// DEPRECATED (mu-v8ye): "vllm" conflated the openai-chat *wire* with a
    /// provider *name*. Prefer a `[[providers.endpoints]]` entry with
    /// `protocol = "openai-chat"`, selected via [`Configured`]. Retained as a
    /// built-in so existing configs/CLI keep working.
    Vllm {
        model: String,
    },
    /// Local ollama server. Wire kind `"ollama"`. Speaks the Anthropic
    /// Messages wire (ollama ≥ v0.14); endpoint defaults to the LAN box
    /// (`http://10.1.1.143:11434`), overridable via `OLLAMA_API_BASE`.
    /// (beads mu-818c, mu-fmas)
    Ollama {
        model: String,
    },
    /// A config-defined provider (`[[providers.endpoints]]`, mu-v8ye). The
    /// name resolves to a `(protocol, base_url, api_key_env)` triple at
    /// selection time; the daemon carries the resolved parts on the wire so
    /// the provider factory needs no config access. Wire kind `"configured"`.
    Configured {
        /// The config entry's `name` (for diagnostics/labels).
        name: String,
        /// Resolved wire protocol (kebab-case: `openai-chat`,
        /// `anthropic-messages`, `openai-responses`).
        protocol: String,
        /// Resolved base URL (after any `<NAME>_BASE_URL` override).
        base_url: String,
        /// Resolved API key (already read from `api_key_env`, if any). Empty
        /// for auth-less local servers.
        ///
        /// SECRET-BEARING: when non-empty this travels selection→daemon over
        /// the JSON-RPC channel (trusted local IPC). Never log this variant
        /// verbatim — redact `api_key` in any diagnostic that serializes a
        /// `ProviderSelector`.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        api_key: String,
        model: String,
        /// mu-iah94: `[[providers.endpoints]].prompt_caching`, carried so the
        /// factory can pick the anthropic-messages dialect (native cached vs
        /// ollama-compat) without config access. `None` = infer from
        /// `api_key` presence. Additive/optional: absent on old selectors.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt_caching: Option<bool>,
    },
}

impl ProviderSelector {
    /// The provider's NAME: what a rate card, a route-catalog entry, a log
    /// field or an event label calls this endpoint.
    ///
    /// For the built-in variants the name is the wire `kind` discriminant
    /// (`"openrouter"`, `"ollama"`, ...). For [`Configured`] it is the
    /// operator's `[[providers.endpoints]].name`, which is the point of
    /// mu-v8ye: two endpoints that both speak `openai-chat` to two different
    /// boxes are two different providers, and only the name tells them apart.
    ///
    /// This is NOT the wire protocol and NOT the vendor. A local server
    /// reached over the OpenAI-compatible wire has protocol `openai-chat`
    /// and vendor "whatever is loaded on that box"; its provider name is
    /// whatever the operator called it. Code that wants to label a provider
    /// should ask here instead of matching the variants itself — deriving
    /// the label by hand is how a local endpoint ends up reported as a
    /// hosted vendor.
    ///
    /// [`Configured`]: ProviderSelector::Configured
    pub fn provider_name(&self) -> &str {
        match self {
            Self::AnthropicApi { .. } => "anthropic_api",
            Self::AnthropicOauth { .. } => "anthropic_oauth",
            Self::OpenaiApi { .. } => "openai_api",
            Self::OpenaiCodex { .. } => "openai_codex",
            Self::Openrouter { .. } => "openrouter",
            Self::Vllm { .. } => "vllm",
            Self::Ollama { .. } => "ollama",
            Self::Configured { name, .. } => name,
        }
    }

    /// The model id this selector asks that provider for.
    pub fn model(&self) -> &str {
        match self {
            Self::AnthropicApi { model }
            | Self::AnthropicOauth { model }
            | Self::OpenaiApi { model }
            | Self::OpenaiCodex { model }
            | Self::Openrouter { model }
            | Self::Vllm { model }
            | Self::Ollama { model }
            | Self::Configured { model, .. } => model,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AskSessionRequest {
    pub session_id: String,
    pub user_message: String,
    /// mu-vcbm: per-turn reasoning-effort selection (`/effort`). `None`
    /// ⇒ leave the session's standing effort unchanged. `Some(level)`
    /// updates it STICKILY — it applies to this turn and persists for
    /// subsequent turns until changed again. The daemon carries it on
    /// the resulting `AgentInput::UserMessage`; the agent loop maps it
    /// onto the provider's thinking/reasoning directive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

impl AskSessionRequest {
    pub const METHOD: &'static str = "ask_session";
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AskSessionResponse {
    /// Acknowledgement that the request was accepted; the actual content
    /// is delivered via `session.*` notifications. Final terminator is
    /// the `session.done` notification.
    pub accepted: bool,
    /// The session-log id of this ask's `command_received`, when the ask
    /// was journaled into the session's own log. The turn's receipt names
    /// it: `command_receipts[].command_event_id` on `session.done`, and
    /// `command_event_id` on the log's `command_succeeded`/`command_failed`
    /// line. A
    /// client whose request id the daemon rewrote (a NATS command, mu-051
    /// P7) matches its turn by this. Absent when the session's log has no
    /// disk writer, where the receipt is written at once instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_event_id: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CancelSessionRequest {
    pub session_id: String,
}

impl CancelSessionRequest {
    pub const METHOD: &'static str = "cancel_session";
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CancelSessionResponse {
    pub cancelled: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CloseSessionRequest {
    pub session_id: String,
}

impl CloseSessionRequest {
    pub const METHOD: &'static str = "close_session";
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CloseSessionResponse {
    pub closed: bool,
}

/// Query a session's running totals (mu-027). The result is a
/// snapshot, derived from the session's durable event log.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionStatsRequest {
    pub session_id: String,
}

impl SessionStatsRequest {
    pub const METHOD: &'static str = "session.stats";
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionStatsResponse {
    pub session_id: String,
    /// Provider kind from the wire protocol (e.g. "openai_codex").
    /// None if no SessionCreated event has been recorded (shouldn't
    /// happen in normal use; defensive).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Unix ms of the first event (typically SessionCreated).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at_unix_ms: Option<u64>,
    /// Unix ms of the most recent event.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_activity_unix_ms: Option<u64>,
    /// Total event count in the log.
    pub event_count: u32,
    /// Number of completed ask_session round-trips.
    pub ask_count: u32,
    /// Sum of Done.turn_count across all asks.
    pub total_turn_count: u32,
    /// Number of tool invocations.
    pub tool_call_count: u32,
    /// Sum of Done.elapsed_ms across all asks.
    pub elapsed_total_ms: u64,
    /// Aggregated usage across all asks. None if no Done event
    /// reported usage.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<crate::agent::Usage>,
    /// Labels of the task guards this session still holds, in
    /// registration (dataflow) order — e.g. `["agent-loop", "forwarder"]`
    /// (bead mu-0xhja). Present for LIVE sessions on the local daemon and
    /// for CLOSED sessions whose tasks are still draining (the not-yet-
    /// finished labels); omitted once nothing runs, for rehydrated/worker
    /// sessions, and by older daemons that predate the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_guards: Option<Vec<String>>,
}

// ===== mu-038: projection queries (session.list, session.events) =====

/// Filter for `session.list`. All fields optional; default = "all
/// local, no limit." Forward-compat additive: new fields added in
/// future revisions can be ignored by older daemons.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionListFilter {
    /// Include sessions from peer daemons (requires a federating
    /// SessionDiscovery backend like FileBackend or EtcdBackend).
    /// LocalRegistryBackend ignores this flag — it only sees local.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub include_remote: bool,
    /// Only sessions whose parent_session_id matches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
    /// Only sessions in the given status. Default = any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<SessionStatusSummary>,
    /// Only sessions with last_activity_unix_ms >= this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_since_unix_ms: Option<u64>,
    /// Cap response size. 0 or None ⇒ no limit (use cautiously).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

/// Derived summary of where a session is in its lifecycle. Computed
/// from the session's event log (post-mu-035, the live
/// ProviderStatusTracker is authoritative for local sessions).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatusSummary {
    /// No ask in flight; last event was Done/SessionClosed or the
    /// log is empty.
    Idle,
    /// User message arrived; model call may or may not have started.
    Asking,
    /// Model is producing text (text_delta-style activity within the
    /// last ~5s).
    Streaming,
    /// A tool call is in flight (started but not yet completed).
    ToolExecuting,
    /// A session.input_required notification is outstanding; the
    /// session is blocked on a client approve/deny.
    AwaitingInputRequired,
    /// Last completed ask ended cleanly.
    Done,
    /// Last event was Error.
    Errored,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub session_id: String,
    /// Stable per-daemon identifier (UUID generated at startup). Used
    /// by federating discovery backends to disambiguate sessions
    /// across daemons.
    pub daemon_id: String,
    /// True iff this session is in a peer daemon (only ever true with
    /// include_remote + a federating backend).
    pub is_remote: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
    pub provider_kind: String,
    pub model: String,
    pub status: SessionStatusSummary,
    pub started_at_unix_ms: u64,
    pub last_activity_unix_ms: u64,
    pub ask_count: u32,
    pub tool_call_count: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cumulative_usage: Option<crate::agent::Usage>,
    /// Session cost in USD from the daemon's rate card, summed per model
    /// call (`mu_core::session_cost::project`), so a
    /// per-request pricing tier is exact. `None` for an unpriced
    /// (provider, model) pair or a peer that predates the field; a
    /// consumer that recomputes from `cumulative_usage` gets only the
    /// base rate. API-equivalent on a subscription lane. mu-hx0ta.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    /// What `cost_usd` is (per-call exact, base-rate floor, unknown); see
    /// `session_status::CostBasis`. Absent on an older peer = unknown.
    #[serde(default)]
    pub cost_basis: crate::session_status::CostBasis,
    /// Which lane(s) the priced usage ran on (billed / api_equivalent /
    /// mixed); see `session_status::CostLane`. Absent on an older peer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_lane: Option<crate::session_status::CostLane>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionListRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<SessionListFilter>,
}

impl SessionListRequest {
    pub const METHOD: &'static str = "session.list";
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionListResponse {
    pub sessions: Vec<SessionInfo>,
    pub snapshot_at_unix_ms: u64,
    /// Set when `include_remote=true` and one or more peer daemons
    /// failed to respond. Local results are still included.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed_peers: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionEventsRequest {
    pub session_id: String,
    /// Resume cursor from a prior page. Returns events with id > this
    /// value. Omit to start from the beginning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_event_id: Option<u64>,
    /// Page backward: return the newest `limit` events with id < this
    /// value, still in ascending order, and set `prev_event_id` in the
    /// response to page further back. `after_event_id`, if also given,
    /// stays a lower bound. Exclusive with `from_end`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_event_id: Option<u64>,
    /// Page backward from the end of the log: the newest `limit`
    /// events, for a client joining a long session that wants the
    /// most recent page first. Exclusive with `before_event_id`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub from_end: bool,
    /// Cap response size. None or 0 ⇒ a sensible default (200).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Restrict to specific payload kinds (e.g. ["text_delta",
    /// "tool_call"]). Empty/omitted ⇒ all kinds.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kinds_filter: Vec<String>,
}

impl SessionEventsRequest {
    pub const METHOD: &'static str = "session.events";
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionEventsResponse {
    /// Already-serialised SessionEvent values (see event_log.rs for
    /// the shape). Returned as serde_json::Value so wire consumers
    /// can decode lazily without depending on mu-core types.
    pub events: Vec<serde_json::Value>,
    /// Cursor for the next page. None when end_of_log is true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_event_id: Option<u64>,
    /// Backward pages only: pass as `before_event_id` for the next
    /// older page. None when nothing older remains.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prev_event_id: Option<u64>,
    /// No matching event is newer than this page.
    pub end_of_log: bool,
}

/// Join a session (spec mu-051 §9): a remote client's first request to a
/// session. Over NATS its capability is checked like any command's; the
/// reply is what a joining client needs to start rendering — the newest
/// page of the log and the session's current state. The client subscribes
/// to the session's `evt.>` stream BEFORE joining, then drops any streamed
/// line whose id is at or below `last_event_id` (it is in the page, or older
/// than the page and reachable by paging back), so nothing falls between the
/// reply and the stream. Older history is `session.events` with
/// `before_event_id` = `prev_event_id`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionJoinRequest {
    pub session_id: String,
    /// Size of the newest page. None or 0 ⇒ the `session.events` default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

impl SessionJoinRequest {
    pub const METHOD: &'static str = "session.join";
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionJoinResponse {
    /// The session's state, derived from its log after the page was read,
    /// so it is never older than the page.
    pub session: SessionInfo,
    /// The newest events, ascending — what `session.events` with
    /// `from_end` returns. It ends with the join's own `command_received`
    /// line when the session's log is on disk (session-scoped commands
    /// journal into the log they read).
    pub events: Vec<serde_json::Value>,
    /// Pass as `before_event_id` to page further back. None when the page
    /// starts at the beginning of the log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prev_event_id: Option<u64>,
    /// The newest event id in the log when the page was read; the stream
    /// takes over after it. A streamed line at or below it is either in
    /// `events` or older than the page (reachable by paging back from
    /// `prev_event_id`), so a client drops it from the stream either way.
    /// None only for an empty log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_event_id: Option<u64>,
}

/// One open approval prompt (spec mu-051 §8): the value under a
/// `mu_approvals` key, `<daemon>.<session>.<request_id>`, and an element of
/// `session.approvals.list`. Answer it with `session.respond_to_input_required`
/// naming `session_id` and `request_id`. It stops being open when the
/// session logs `input_resolved` for it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApprovalInfo {
    pub daemon_id: String,
    pub session_id: String,
    pub request_id: String,
    pub tool_call_id: String,
    pub tool_name: String,
    pub summary: String,
    pub arguments: serde_json::Value,
    /// When the prompt was raised: its `input_required` line's timestamp.
    pub raised_at_ms: u64,
    /// When the session denies it as a timeout if nobody answers. Absent
    /// when it waits however long.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<u64>,
}

/// List the open approval prompts on this daemon (spec mu-051 §8), for a
/// client that does not read the `mu_approvals` bucket. Daemon-scoped;
/// `session_id` narrows it to one session.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionApprovalsListRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

impl SessionApprovalsListRequest {
    pub const METHOD: &'static str = "session.approvals.list";
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionApprovalsListResponse {
    /// Oldest first.
    pub approvals: Vec<ApprovalInfo>,
}

// ===== mu-035: session.cancel_outstanding =====

/// Cancel the **outstanding provider call** for a session without
/// ending the session itself (mu-035). The agent loop aborts the
/// in-flight stream and surfaces a CancelOutstanding outcome to the
/// loop's outer driver, which decides what to do next (retry on the
/// same provider, fall over to a different one, surface to a human).
///
/// Distinct from `cancel_session`: that ends the session. This kills
/// just the current provider call; the session is still addressable
/// via `ask_session` immediately after.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CancelOutstandingRequest {
    pub session_id: String,
    /// Free-form reason for the cancel. Logged in the event log; not
    /// otherwise interpreted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl CancelOutstandingRequest {
    pub const METHOD: &'static str = "session.cancel_outstanding";
}

/// mu-lzkv6: clear the session's context IN PLACE — conversation
/// history and tool memory drop; session identity, event log, WAL,
/// grants, and system prompt stay. The log gains a ContextCleared
/// marker; continuation/resume projections restart from the latest
/// marker, so earlier history remains on disk and queryable without
/// re-entering the model's context.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClearContextRequest {
    pub session_id: String,
    /// Free-form reason, recorded on the ContextCleared marker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl ClearContextRequest {
    pub const METHOD: &'static str = "session.clear_context";
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClearContextResponse {
    /// True iff the clear input was delivered to the session's loop.
    /// (The loop applies it before its next model call.)
    pub cleared: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CancelOutstandingResponse {
    /// True iff a provider call was actually in flight at the time of
    /// the request. False (with `was_in: Idle`) when the call is a
    /// no-op because nothing was outstanding.
    pub canceled: bool,
    pub was_in: ProviderStatusKind,
}

/// Create a new "child" session that's lineage-aware of `parent_session_id`
/// (mu-031). The child session is fully independent at the runtime
/// level — own agent loop, own event log, own pending-approvals
/// registry — but carries a reference to its parent for audit, and
/// optionally a narrowed `Capability` derived from the parent's
/// (mu-033). v1: the child starts with empty message history;
/// `branched_at_parent_event_id` is recorded for audit/replay but
/// doesn't affect runtime state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DelegateSessionRequest {
    pub parent_session_id: String,
    /// Provider for the child. Independent of the parent's — a child
    /// can use a different provider/model than its parent.
    pub provider: ProviderSelector,
    /// Optional: which event in the parent's log this branched from.
    /// For audit; v1 doesn't act on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branched_at_parent_event_id: Option<u64>,
    /// Optional capability attenuations (mu-033). The child's
    /// effective capability is the intersection of the parent's
    /// capability with this. Any field omitted is "no further
    /// narrowing on this axis from this request." If absent
    /// entirely, the child inherits the parent's capability
    /// unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attenuations: Option<crate::capability::CapabilityAttenuations>,
    /// mu-phl v0 / mu-045: child session's working directory. Same
    /// semantics as [`CreateSessionRequest::cwd`]. None → daemon
    /// fallback (process cwd); see mu-045 for the rationale on why
    /// children do not auto-inherit parent cwd in v0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<std::path::PathBuf>,
}

impl DelegateSessionRequest {
    pub const METHOD: &'static str = "session.delegate";
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DelegateSessionResponse {
    pub child_session_id: String,
}

// ── mu-mh4: session resume (fork-at-tail) ────────────────────────────

/// An OPERATOR-facing reference to a session, syntactically carrying daemon +
/// session components. Both components currently require exact, non-empty text;
/// prefix resolution is not implemented.
///
/// Current runtime behavior: `session.resume` resolves this exact pair against
/// `<events_dir>/<daemon>/<session>.jsonl`; it does not perform prefix matching.
///
/// Two textual forms are accepted (PR #206 contract):
///   - `daemon:session`               — the short form
///   - `mu:<daemon>/<session>`        — the long form
///
/// NOT the fleet-wide identity: that is [`mu_peer::PeerId`], spelled
/// `mu:<daemon>:<session>`, and it is what the dialogue channel and the agent
/// mesh address peers by. The two disagreed silently for a while (mu-uto4) —
/// this type's long form uses a SLASH and would reject a `PeerId`. Convert
/// rather than reparsing: `PeerId::from(&session_ref)` and
/// `SessionRef::try_from(&peer_id)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRef {
    pub daemon: String,
    pub session: String,
}

impl SessionRef {
    /// Parse a `daemon:session` or `mu:<daemon>/<session>` reference.
    /// Returns a human-readable error naming the accepted forms when
    /// the input matches neither.
    pub fn parse(s: &str) -> Result<SessionRef, String> {
        let s = s.trim();
        // Canonical form: mu:<daemon>/<session>
        if let Some(rest) = s.strip_prefix("mu:") {
            let (daemon, session) = rest.split_once('/').ok_or_else(|| {
                format!("invalid session ref `{s}`: canonical form is `mu:<daemon>/<session>`")
            })?;
            if daemon.is_empty() || session.is_empty() {
                return Err(format!(
                    "invalid session ref `{s}`: both daemon and session are required"
                ));
            }
            return Ok(SessionRef {
                daemon: daemon.to_string(),
                session: session.to_string(),
            });
        }
        // Short form: daemon:session
        let (daemon, session) = s.split_once(':').ok_or_else(|| {
            format!(
                "invalid session ref `{s}`: expected `daemon:session` \
                 or canonical `mu:<daemon>/<session>`"
            )
        })?;
        if daemon.is_empty() || session.is_empty() {
            return Err(format!(
                "invalid session ref `{s}`: both daemon and session are required"
            ));
        }
        Ok(SessionRef {
            daemon: daemon.to_string(),
            session: session.to_string(),
        })
    }

    /// Render in this type's long `mu:<daemon>/<session>` form. For the
    /// fleet-wide identity of the same session, go through
    /// [`mu_peer::PeerId`] instead.
    pub fn to_canonical(&self) -> String {
        format!("mu:{}/{}", self.daemon, self.session)
    }
}

impl std::fmt::Display for SessionRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.to_canonical())
    }
}

impl From<&SessionRef> for mu_peer::PeerId {
    /// An operator's reference as the fleet-wide identity. Lossless: both name
    /// a daemon and a session.
    fn from(r: &SessionRef) -> Self {
        mu_peer::PeerId::mu_session(&r.daemon, &r.session)
    }
}

impl TryFrom<&mu_peer::PeerId> for SessionRef {
    type Error = String;

    /// A fleet identity as an operator reference. Fails for anything that does
    /// not name a session on a mu daemon — a `cc:` peer has no daemon, and
    /// `mu:<daemon>` alone has no session, so neither is a `SessionRef`.
    /// Before mu-uto4 the short-form parser accepted `cc:<uuid>` as
    /// daemon=`cc`, which produced a confusing "session not found" much later.
    fn try_from(p: &mu_peer::PeerId) -> Result<Self, Self::Error> {
        let mu = p
            .as_mu()
            .ok_or_else(|| format!("`{p}` is not a mu peer, so it names no session"))?;
        let session = mu
            .session
            .ok_or_else(|| format!("`{p}` names a daemon but no session on it"))?;
        Ok(SessionRef {
            daemon: mu.daemon.to_string(),
            session: session.to_string(),
        })
    }
}

#[cfg(test)]
mod provider_selector_name_tests {
    use super::*;

    /// Every built-in variant reports the wire `kind` discriminant as its
    /// name, so the rate cards, the route catalog and the log fields keep
    /// reading what they always read.
    #[test]
    fn built_in_variants_report_their_wire_kind() {
        let cases: [(ProviderSelector, &str); 7] = [
            (
                ProviderSelector::AnthropicApi { model: "m".into() },
                "anthropic_api",
            ),
            (
                ProviderSelector::AnthropicOauth { model: "m".into() },
                "anthropic_oauth",
            ),
            (
                ProviderSelector::OpenaiApi { model: "m".into() },
                "openai_api",
            ),
            (
                ProviderSelector::OpenaiCodex { model: "m".into() },
                "openai_codex",
            ),
            (
                ProviderSelector::Openrouter { model: "m".into() },
                "openrouter",
            ),
            (ProviderSelector::Vllm { model: "m".into() }, "vllm"),
            (ProviderSelector::Ollama { model: "m".into() }, "ollama"),
        ];
        for (selector, expected) in cases {
            assert_eq!(selector.provider_name(), expected);
            assert_eq!(selector.model(), "m");
        }
    }

    /// The mu-v8ye case this method exists for: a config-defined endpoint is
    /// named by the operator, NOT by its wire protocol. Here the protocol is
    /// `openai-chat` — the same wire OpenAI and OpenRouter speak — and the
    /// box is on the LAN, so anything that derived a label from the protocol
    /// would report a local model as a hosted vendor.
    #[test]
    fn a_configured_endpoint_is_named_by_the_operator_not_its_protocol() {
        let selector = ProviderSelector::Configured {
            name: "flashnext".into(),
            protocol: "openai-chat".into(),
            base_url: "http://127.0.0.1:8081".into(),
            api_key: String::new(),
            model: "qwen3.8-flash-next".into(),
            prompt_caching: None,
        };
        assert_eq!(selector.provider_name(), "flashnext");
        assert_eq!(selector.model(), "qwen3.8-flash-next");
    }

    /// Two endpoints on the same protocol are two providers. The name is the
    /// only thing that separates them, which is why callers must ask for it
    /// rather than match the variant.
    #[test]
    fn two_configured_endpoints_on_one_protocol_keep_separate_names() {
        let make = |name: &str, base: &str| ProviderSelector::Configured {
            name: name.into(),
            protocol: "openai-chat".into(),
            base_url: base.into(),
            api_key: String::new(),
            model: "m".into(),
            prompt_caching: None,
        };
        let a = make("card1", "http://172.16.0.11:8081");
        let b = make("card2", "http://172.16.0.12:8081");
        assert_eq!(a.provider_name(), "card1");
        assert_eq!(b.provider_name(), "card2");
        assert_ne!(a.provider_name(), b.provider_name());
    }

    /// `provider_name` borrows from the selector rather than cloning, which
    /// is what let the callers drop their owned pairs.
    #[test]
    fn the_name_borrows_from_the_selector() {
        let selector = ProviderSelector::Openrouter {
            model: "z-ai/glm-5.2".into(),
        };
        let name: &str = selector.provider_name();
        let model: &str = selector.model();
        assert_eq!(format!("{name}/{model}"), "openrouter/z-ai/glm-5.2");
    }
}

#[cfg(test)]
mod session_ref_peer_id_tests {
    use super::*;
    use mu_peer::PeerId;

    /// The two spellings now interoperate by conversion instead of by hoping
    /// a parser accepts the other's output (mu-uto4).
    #[test]
    fn session_refs_and_peer_ids_convert_both_ways() {
        let r = SessionRef::parse("mu:100c058851c356a5/session-2").expect("parse");
        let p = PeerId::from(&r);
        assert_eq!(p.to_string(), "mu:100c058851c356a5:session-2");
        assert_eq!(SessionRef::try_from(&p).unwrap(), r);
    }

    /// A peer id this type cannot represent is refused up front, rather than
    /// parsing into nonsense that fails later at lookup.
    #[test]
    fn peer_ids_that_name_no_session_are_refused() {
        for s in [
            "cc:17302f24-836a-4f82-a988-cb711338e6e7",
            "mu:100c058851c356a5",
        ] {
            assert!(SessionRef::try_from(&PeerId::parse(s)).is_err(), "{s}");
        }
    }

    /// The long form still uses a slash, and a peer id is still not one — the
    /// point is that conversion exists, not that the parsers merged.
    #[test]
    fn a_peer_id_is_still_not_parseable_as_a_session_ref_long_form() {
        assert!(SessionRef::parse("mu:100c058851c356a5:session-2").is_err());
    }
}

/// `session.resume` — STRICT fork-at-tail. The daemon resolves the
/// predecessor session, projects its log to the last clean boundary
/// ([`crate::agent::continuation::project_strict`]), and — only if the
/// log is clean — births a fresh live session parented on the dead one,
/// seeded with the continuation history. A ragged log is REFUSED with a
/// precise diagnosis (which record, what's missing). It does not silently
/// truncate; [`RecoverSessionRequest`] is the recovery path.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResumeSessionRequest {
    /// The predecessor session, as `daemon:session` or
    /// `mu:<daemon>/<session>` (both parsed by [`SessionRef::parse`]).
    pub session_ref: String,
    /// Provider for the resumed (live) session. Independent of the
    /// predecessor's — resume can switch providers (e.g. away from the
    /// one that died).
    pub provider: ProviderSelector,
    /// Optional capability attenuations for the resumed session
    /// (mu-033 intersection-only semantics). When present, the resumed
    /// session's capability is the predecessor's ∩ these — so a resume
    /// can ONLY narrow, never widen. This is the hook that lets resume
    /// double as voluntary-least-privilege (fork your own memory into a
    /// read-only child); the RPC does not preclude it. None → the
    /// resumed session gets a fresh root capability.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attenuations: Option<crate::capability::CapabilityAttenuations>,
    /// Working directory for the resumed session (same semantics as
    /// [`CreateSessionRequest::cwd`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<std::path::PathBuf>,
    /// Actor requesting the resume (operator / agent id). Recorded on
    /// the `HeadAttached` event for attribution. None → "operator".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    /// mu-io71s: opt-in launch-capability grant for a cross-daemon resume.
    /// When `true`, a cross-daemon resume (predecessor dead on a different
    /// daemon) grants the launch capability (root + the daemon's launch tool
    /// grant) instead of failing closed to `read_only`. This is the
    /// explicit re-grant the mu-mh4 fail-closed floor requires: the
    /// widening is caller-supplied, not inferred from a daemon-id string
    /// compare (which is `rand::random()` per process and reclassifies a
    /// restricted session as cross-daemon after a restart). Default
    /// `false` → cross-daemon resume fails closed to `read_only`, same as
    /// the same-daemon cold case. mu-solo `--resume` passes `true` (it
    /// spawns its own daemon, so the resuming daemon IS the launch
    /// authority).
    #[serde(default)]
    pub grant_launch_capability: bool,
    /// mu-io71s: autonomy grant for the resumed session. When
    /// `grant_launch_capability` is true, this is granted DIRECTLY on the
    /// launch capability (like `create_session` does), NOT via attenuation
    /// (which intersects and can never widen root's Disallowed autonomy).
    /// When `grant_launch_capability` is false, this is ignored (the
    /// fail-closed read_only floor has no autonomy to grant). None →
    /// Disallowed (the root default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub autonomy: Option<crate::capability::AutonomyCapability>,
    /// mu-049: the role to fall back through (see
    /// [`CreateSessionRequest::role`]). `None` → the predecessor's role,
    /// from its log's `FallbackArmed` record, if it had one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// mu-051 P8b: as [`CreateSessionRequest::approver`]; the new head
    /// declares its own, nothing is taken from the predecessor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approver: Option<Approver>,
    /// mu-051 P8b: as [`CreateSessionRequest::deny_after_secs`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deny_after_secs: Option<u64>,
}

impl ResumeSessionRequest {
    pub const METHOD: &'static str = "session.resume";
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResumeSessionResponse {
    /// The new live session's id.
    pub session_id: String,
    /// The predecessor session id that was forked from.
    pub predecessor_session_id: String,
    /// The event id in the predecessor's log this forked at (the clean
    /// boundary). None when forked at the empty conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branched_at_event_id: Option<u64>,
    /// Number of messages seeded into the resumed session from the
    /// continuation projection.
    pub seeded_message_count: usize,
    /// mu-049: as [`CreateSessionResponse::fallback_unrunnable`] — the
    /// role's ranks this resumed session cannot fall back to.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fallback_unrunnable: Vec<String>,
}

/// `session.recover` (mu-resume-recover-cli-epfx) — resume a log that
/// `session.resume` refuses. By default it only diagnoses: where the new
/// head would fork, what past that point it would leave behind, which open
/// tool calls it would close. With `apply`, a new head is born exactly as
/// `session.resume` births one, under the same capability rules, forked at
/// the last clean boundary. The recovered log is only read, never written:
/// the ragged tail stays on disk, uninherited, and closing results live in
/// the new head's seed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecoverSessionRequest {
    /// The session to recover and the new head's settings, as for resume.
    /// `resume.session_ref` names the damaged log.
    #[serde(flatten)]
    pub resume: ResumeSessionRequest,
    /// Birth the head. False → diagnose only.
    #[serde(default)]
    pub apply: bool,
    /// Answer tool calls the dead session left open with `is_error`
    /// results in the new head's history instead of forking before the
    /// turn that made them, so a call that keeps killing the session is not
    /// run again.
    #[serde(default)]
    pub close_calls: bool,
    /// For a legacy head (attached without recording what it inherited):
    /// the log it forked from, as `daemon:session`. Its history up to the
    /// fork is rebuilt from that log and verified against the head.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub predecessor_ref: Option<String>,
}

impl RecoverSessionRequest {
    pub const METHOD: &'static str = "session.recover";
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecoverSessionResponse {
    /// True when a head was born; false for a diagnosis.
    pub applied: bool,
    /// The damaged session's id.
    pub predecessor_session_id: String,
    /// The event in the recovered log the new head forks (or would fork)
    /// at. None → the empty conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branched_at_event_id: Option<u64>,
    /// Messages the new head is (or would be) seeded with.
    pub seeded_message_count: usize,
    /// What was ragged past the fork, when anything was. That part is not
    /// inherited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub damage: Option<String>,
    /// Tool call ids answered with closing `is_error` results.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub closed_calls: Vec<String>,
    /// The predecessor a legacy head's inherited history was rebuilt from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rebuilt_from: Option<String>,
    /// How many unreadable lines trail the log's last readable event
    /// (writes a crash cut off). They are skipped.
    #[serde(default)]
    pub torn_lines: usize,
    /// The new live head, when applied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// The new head as `daemon:session`, the ref that resumes it later
    /// (bare session ids repeat across daemons).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_ref: Option<String>,
    /// As [`ResumeSessionResponse::fallback_unrunnable`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fallback_unrunnable: Vec<String>,
}

impl RecoverSessionResponse {
    /// Nothing to recover from: `session.resume` would accept the log as it
    /// is (torn trailing lines alone do not stop it; they are skipped).
    pub fn is_clean(&self) -> bool {
        self.damage.is_none() && self.closed_calls.is_empty() && self.rebuilt_from.is_none()
    }
}

/// Respond to an outstanding `session.input_required` notification
/// (mu-029). The daemon blocks the corresponding tool call until
/// the client sends this back. `request_id` identifies which prompt
/// is being answered; `decision` is approve or deny.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RespondToInputRequiredRequest {
    pub session_id: String,
    pub request_id: String,
    pub decision: ApprovalDecision,
}

impl RespondToInputRequiredRequest {
    pub const METHOD: &'static str = "session.respond_to_input_required";
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RespondToInputRequiredResponse {
    /// True if the daemon found the pending request and relayed
    /// the decision. False if the request_id was unknown (already
    /// answered, timed out, or never existed).
    pub accepted: bool,
}

/// mu-k56u: switch provider+model on an existing session between turns.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SetRouteRequest {
    pub session_id: String,
    pub provider: ProviderSelector,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_hash: Option<String>,
}

impl SetRouteRequest {
    pub const METHOD: &'static str = "session.set_route";
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SetRouteResponse {
    pub provider_kind: String,
    pub model: String,
}

// ── generic config-plane message (mu-context-limits-wire phase 2) ────
//
// `session.get_config` / `session.set_config` are deliberately GENERIC:
// they carry key→value pairs, not a fixed field per setting. The set of
// addressable keys lives in the daemon handler's registry (the first is
// `context.soft_limit`); adding a key never changes these wire types.
// Both are gated on the session's `ConfigCapability` axis (get needs
// ReadOnly+, set needs ReadWrite). Selective by construction: get returns
// ONLY the requested keys; the daemon never volunteers the whole config.

/// Read named config keys. Each key is a dotted path (e.g.
/// `"context.soft_limit"`). The sentinel `"*"` asks for the entire
/// readable config and must be sent explicitly; an empty `keys`
/// returns nothing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GetConfigRequest {
    pub session_id: String,
    #[serde(default)]
    pub keys: Vec<String>,
}

impl GetConfigRequest {
    pub const METHOD: &'static str = "session.get_config";
    /// Explicit sentinel for "the whole readable config".
    pub const ALL: &'static str = "*";
}

/// The requested keys and their current values — never more than asked.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GetConfigResponse {
    pub values: std::collections::BTreeMap<String, serde_json::Value>,
}

/// One `key → value` assignment in a [`SetConfigRequest`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConfigEntry {
    pub key: String,
    pub value: serde_json::Value,
}

/// Write named config keys. Each entry is validated and applied
/// independently; the response reports per-key success/failure (one bad
/// key doesn't sink the others).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SetConfigRequest {
    pub session_id: String,
    pub entries: Vec<ConfigEntry>,
}

impl SetConfigRequest {
    pub const METHOD: &'static str = "session.set_config";
}

/// One successfully-applied key, with its effective (possibly
/// normalized) value.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConfigApplied {
    pub key: String,
    pub value: serde_json::Value,
}

/// One rejected key, with a human-readable reason (unknown key,
/// validation failure, read-only key, …).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConfigRejected {
    pub key: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SetConfigResponse {
    pub applied: Vec<ConfigApplied>,
    pub rejected: Vec<ConfigRejected>,
}

// ── mu-slat: spawned worker sessions ─────────────────────────────────

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpawnWorkerRequest {
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Optional worker label. Serialized as `pot_name` — fossil wire
    /// name from the deleted pot era, kept for client compatibility
    /// (mu-hqr6).
    #[serde(default, rename = "pot_name", skip_serializing_if = "Option::is_none")]
    pub worker_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pot_template: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
}

impl SpawnWorkerRequest {
    pub const METHOD: &'static str = "session.spawn_worker";
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpawnWorkerResponse {
    pub session_id: String,
    /// Worker label. Serialized as `pot_name` — fossil wire name from
    /// the deleted pot era, kept for client compatibility (mu-hqr6).
    #[serde(rename = "pot_name")]
    pub worker_name: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerStatus {
    Spawning,
    Running,
    Done { exit_code: i32, elapsed_ms: u64 },
    Failed { reason: String },
}

#[cfg(test)]
mod session_ref_tests {
    use super::SessionRef;

    #[test]
    fn parses_short_form() {
        let r = SessionRef::parse("daemonABC:session-1").expect("short form");
        assert_eq!(r.daemon, "daemonABC");
        assert_eq!(r.session, "session-1");
        assert_eq!(r.to_canonical(), "mu:daemonABC/session-1");
    }

    #[test]
    fn parses_canonical_form() {
        let r = SessionRef::parse("mu:b533a22e600b31e0/session-1").expect("canonical");
        assert_eq!(r.daemon, "b533a22e600b31e0");
        assert_eq!(r.session, "session-1");
    }

    #[test]
    fn canonical_round_trips() {
        let r = SessionRef::parse("mu:d/s").unwrap();
        assert_eq!(SessionRef::parse(&r.to_canonical()).unwrap(), r);
    }

    #[test]
    fn rejects_missing_separator() {
        let err = SessionRef::parse("justonepart").unwrap_err();
        assert!(err.contains("daemon:session"), "{err}");
        assert!(err.contains("mu:<daemon>/<session>"), "{err}");
    }

    #[test]
    fn rejects_empty_parts() {
        assert!(SessionRef::parse("daemon:").is_err());
        assert!(SessionRef::parse(":session").is_err());
        assert!(SessionRef::parse("mu:/session").is_err());
        assert!(SessionRef::parse("mu:daemon/").is_err());
    }

    #[test]
    fn canonical_takes_precedence_over_colon_split() {
        // "mu:" prefix routes to canonical parsing, so the FIRST slash
        // splits daemon/session — a colon inside is not a separator.
        let r = SessionRef::parse("mu:dae/sess").unwrap();
        assert_eq!(r.daemon, "dae");
        assert_eq!(r.session, "sess");
    }
}
