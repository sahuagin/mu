//! Pluggable session discovery (mu-038).
//!
//! `SessionDiscovery` abstracts "what sessions are visible to this
//! daemon" so that:
//!
//!   - the in-process registry (this daemon's own `Sessions` map) is
//!     the default zero-config backend (LocalRegistryBackend),
//!   - a future file-based backend can announce sessions cross-daemon
//!     on the same machine (FileBackend),
//!   - a future etcd-based backend can announce sessions cross-machine
//!     in a cluster (EtcdBackend, paired with a cluster-service per
//!     memory `d32898bd`),
//!
//! all behind the same trait. The `session.list` dispatch handler
//! reads through this trait — it never speaks to the in-memory map
//! directly — so adding a new backend is a code-add, not a code-edit.
//!
//! v1 ships only LocalRegistryBackend. FileBackend and EtcdBackend
//! are sketched in `specs/mu-038-projection-queries-and-discovery.md`
//! and will be implemented in follow-up changes.

use std::sync::Arc;

pub mod file_backend;
pub mod local_registry;

pub use file_backend::FileBackend;
pub use local_registry::LocalRegistryBackend;

use async_trait::async_trait;

use mu_core::event_log::{EventActor, EventPayload, SessionEvent, SessionEventLog};
use mu_core::protocol::{SessionInfo, SessionListFilter, SessionStatusSummary};

/// Info a daemon publishes to the discovery layer for one of its
/// local sessions. Backends that federate (file, etcd) serialise
/// this to their substrate; LocalRegistryBackend ignores it (the
/// in-memory `Sessions` map is the authoritative source).
#[derive(Debug, Clone)]
pub struct LocalSessionInfo {
    pub session_id: String,
    pub daemon_id: String,
    pub parent_session_id: Option<String>,
    pub event_log: Arc<SessionEventLog>,
}

/// Errors a discovery backend can surface. Most are best-effort:
/// `list` MAY return a `PartialFailure` carrying any local results
/// plus the names of peer backends that failed (INV-2 in mu-038).
#[derive(Debug, thiserror::Error)]
pub enum DiscoveryError {
    #[error("backend error: {0}")]
    Backend(String),
    /// Returned by federating backends when some peers were
    /// unreachable. `local` is the slice of results we DID get.
    #[error("partial failure (peers down: {failed_peers:?})")]
    PartialFailure {
        local: Vec<SessionInfo>,
        failed_peers: Vec<String>,
    },
}

#[async_trait]
pub trait SessionDiscovery: Send + Sync {
    /// Enumerate sessions visible to this daemon. LocalRegistry
    /// returns only this daemon's sessions; federating backends
    /// (File, Etcd) include peers when `filter.include_remote` is
    /// set.
    async fn list(&self, filter: &SessionListFilter) -> Result<Vec<SessionInfo>, DiscoveryError>;

    /// Announce that a local session exists. Best-effort: failures
    /// are logged but do not propagate. LocalRegistry is a no-op
    /// (the in-memory map is the source of truth); federating
    /// backends write the entry to their substrate.
    async fn announce(&self, _info: LocalSessionInfo) -> Result<(), DiscoveryError> {
        Ok(())
    }

    /// Note a session's departure. Same best-effort semantics.
    async fn withdraw(&self, _session_id: &str) -> Result<(), DiscoveryError> {
        Ok(())
    }
}

// ── Free helper: derive SessionStatusSummary from a log ─────────────

/// How fresh "last text activity" must be for `Streaming` to win
/// over `Done`. Anything older than this falls through to derived-
/// from-last-event-kind logic.
const STREAMING_RECENCY_MS: u64 = 5_000;

/// Compute the session's status purely from its event log.
///
/// Post-mu-035, the live `ProviderStatusTracker` is the authoritative
/// source for local sessions; this remains the source for sessions in
/// peer daemons whose tracker isn't reachable. Both must agree at
/// rest (after Done events have landed in the log).
pub fn derive_status(log: &SessionEventLog) -> SessionStatusSummary {
    let events = log.snapshot();
    derive_status_from_events(&events, now_unix_ms())
}

pub fn derive_status_from_events(
    events: &[SessionEvent],
    now_unix_ms: u64,
) -> SessionStatusSummary {
    if events.is_empty() {
        return SessionStatusSummary::Idle;
    }

    // Walk in reverse for the most recent terminal/error marker.
    let mut last_kind: Option<&EventPayload> = None;
    let mut last_user_message_ts: Option<u64> = None;
    let mut last_assistant_message_ts: Option<u64> = None;
    let mut last_done_ts: Option<u64> = None;
    let mut pending_tool_call_call_id: Option<String> = None;
    let mut input_required_open = false;
    // mu-051 P8a: prompts the log shows raised and not yet settled.
    let mut open_prompts: std::collections::HashSet<&str> = std::collections::HashSet::new();

    for ev in events {
        match &ev.payload {
            EventPayload::SessionCreated { .. } => {}
            EventPayload::InputRequired { request_id, .. } => {
                open_prompts.insert(request_id);
            }
            EventPayload::InputResolved { request_id, .. } => {
                open_prompts.remove(request_id.as_str());
            }
            EventPayload::UserMessage { .. } => {
                last_user_message_ts = Some(ev.timestamp_unix_ms);
                input_required_open = false;
            }
            EventPayload::AssistantMessageEvent { .. } => {
                last_assistant_message_ts = Some(ev.timestamp_unix_ms);
            }
            EventPayload::ToolCall { call_id, .. } => {
                pending_tool_call_call_id = Some(call_id.clone());
            }
            EventPayload::ToolResult { call_id, .. } => {
                if pending_tool_call_call_id.as_ref() == Some(call_id) {
                    pending_tool_call_call_id = None;
                }
            }
            EventPayload::Done { .. } => {
                last_done_ts = Some(ev.timestamp_unix_ms);
                pending_tool_call_call_id = None;
                input_required_open = false;
            }
            EventPayload::Error { .. } => {
                return SessionStatusSummary::Errored;
            }
            EventPayload::Callout { category, .. } => {
                // input_required round-trips are recorded as a callout
                // today; switch to a dedicated event if/when needed.
                if category == "input_required" || category == "approval" {
                    input_required_open = true;
                } else if category == "input_required_resolved" || category == "approval_resolved" {
                    input_required_open = false;
                }
            }
            EventPayload::SessionClosed => return SessionStatusSummary::Idle,
            EventPayload::ContextAssembly { .. } => {}
            // mu-za92: compaction audit record; not status-driving.
            EventPayload::CompactionAssembly { .. } => {}
            // mu-recall-provenance-audit-vnc9.1: recall provenance
            // audit record; not status-driving.
            EventPayload::RecallProvenance { .. } => {}
            // mu-051 P8b: the prompt it concerns already drives status.
            EventPayload::Attention { .. } => {}
            // ProviderStatusUpdate is a lifecycle marker (mu-pex
            // Phase 1.5), not a session-status-driving event. The
            // tracker has its own derivation via the live wire
            // notification; for derive_status_from_events we ignore.
            EventPayload::ProviderStatusUpdate { .. } => {}
            // mu-036: autonomous-loop events are observability,
            // not status-driving. The status derivation looks at
            // ask/done/error events; autonomy events bracket those.
            EventPayload::AutonomousIterationStarted { .. }
            | EventPayload::AutonomousIterationCompleted { .. }
            | EventPayload::AutonomousScheduledWakeup { .. }
            | EventPayload::AutonomousTerminated { .. }
            // mu-lho: mailbox events don't drive session-status
            // derivation; they're a parallel projection of their own.
            | EventPayload::MailboxMessagePosted { .. }
            | EventPayload::MailboxMessageConsumed { .. }
            // mu-5g7i: TaskTelemetry is a derived projection of Done;
            // status derivation already handles Done above.
            | EventPayload::TaskTelemetry { .. }
            // mu-gdwd: boundary-validation errors are logged but don't
            // drive session-status derivation.
            | EventPayload::ErrorInvalidMessage { .. }
            // mu-k56u: provider switch is an identity change, not
            // a status-driving event.
            | EventPayload::ProviderSwitched { .. }
            // mu-lzkv6: clear marker is history bookkeeping, not
            // status-driving.
            | EventPayload::ContextCleared { .. }
            | EventPayload::SpendUnaccounted { .. }
            | EventPayload::SpendArmed { .. }
            | EventPayload::GrantsArmed { .. }
            | EventPayload::CostCarried { .. }
            | EventPayload::ProviderUsageLimit { .. }
            | EventPayload::FallbackArmed { .. }
            | EventPayload::CapsCarried { .. }
            // mu-slat: worker lifecycle events are supervisor-side
            // bookkeeping, not session-status-driving.
            | EventPayload::WorkerSpawned { .. }
            | EventPayload::WorkerExited { .. }
            | EventPayload::WorkerFailed { .. }
            | EventPayload::WorkerTimeout { .. }
            // mu-session-context-orchestration-rurq.7: obligation/terminal
            // records are durability bookkeeping, not status-driving.
            | EventPayload::WorkerAssignmentObligation { .. }
            | EventPayload::WorkerTerminalResult { .. }
            // mu-operator-mark-5mwr: operator judgment, not
            // session-status-driving.
            | EventPayload::OperatorMark { .. }
            // mu-mh4: a compensating tombstone over a poisoned record,
            // or a live-head attach (resume) — neither is
            // session-status-driving.
            | EventPayload::Tombstone { .. }
            | EventPayload::HeadAttached { .. }
            | EventPayload::ContinuationSeeded { .. }
            // spec mu-046: command/receipt records are border
            // bookkeeping, not session-status-driving.
            | EventPayload::CommandReceived { .. }
            | EventPayload::CommandSucceeded { .. }
            | EventPayload::CommandFailed { .. }
            | EventPayload::CommandRejected { .. }
            // mu-context-limits-wire / mu-09z5y: the resolved-config and
            // exec-context snapshots are config audit, not
            // session-status-driving.
            | EventPayload::SessionConfigResolved { .. }
            | EventPayload::ExecContext { .. }
            | EventPayload::SessionOrigin { .. } => {}
        }
        last_kind = Some(&ev.payload);
    }

    if matches!(last_kind, Some(EventPayload::Error { .. })) {
        return SessionStatusSummary::Errored;
    }
    if matches!(last_kind, Some(EventPayload::SessionClosed)) {
        return SessionStatusSummary::Idle;
    }
    if input_required_open || !open_prompts.is_empty() {
        return SessionStatusSummary::AwaitingInputRequired;
    }
    if pending_tool_call_call_id.is_some() {
        return SessionStatusSummary::ToolExecuting;
    }

    // The session might be mid-stream — agent loop has emitted text
    // deltas but no Done yet. We don't log text_delta events, but
    // an AssistantMessage arriving without a Done shortly after is
    // the marker. Use "most recent assistant message later than
    // most recent Done" as the streaming proxy.
    let recent_assistant = last_assistant_message_ts
        .map(|t| (now_unix_ms.saturating_sub(t)) < STREAMING_RECENCY_MS)
        .unwrap_or(false);
    if recent_assistant && last_assistant_message_ts > last_done_ts {
        return SessionStatusSummary::Streaming;
    }

    // User message but no assistant response yet → Asking.
    if last_user_message_ts > last_done_ts.or(last_assistant_message_ts) {
        return SessionStatusSummary::Asking;
    }

    if last_done_ts.is_some() {
        return SessionStatusSummary::Done;
    }
    SessionStatusSummary::Idle
}

/// Cheap helper — keeps `derive_status` independent of any agent
/// loop or session machinery.
pub fn now_unix_ms() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

// ── derive_session_info: shared between LocalRegistry and dispatch ──

/// Derive `SessionInfo` from a local session's `(session_id, log,
/// parent_session_id)` triple. `daemon_id` is the running daemon's
/// stable id; `is_remote` is `false` for sessions in this daemon
/// (federating backends overwrite when they federate).
pub fn derive_session_info(
    session_id: &str,
    log: &SessionEventLog,
    parent_session_id: Option<String>,
    daemon_id: &str,
) -> SessionInfo {
    let (provider_kind, model) = log
        .provider_info()
        .unwrap_or_else(|| ("unknown".into(), "unknown".into()));
    // The log prices itself: per call under the card in force at each
    // call, legacy Done-only asks at the base rate under THEIR card (a
    // floor, labelled), unknown when any usage ran under a card mu has no
    // rate for — never the cumulative usage under the current card, which
    // is neither exact nor a bound (rounds 7-10).
    let cost = log.session_cost();
    let (cost_usd, cost_basis, cost_lane) = (cost.known(), cost.basis, Some(cost.lane));
    SessionInfo {
        session_id: session_id.to_string(),
        daemon_id: daemon_id.to_string(),
        is_remote: false,
        parent_session_id,
        provider_kind,
        model,
        status: derive_status(log),
        started_at_unix_ms: log.started_at_unix_ms().unwrap_or(0),
        last_activity_unix_ms: log.last_activity_unix_ms().unwrap_or(0),
        ask_count: log.ask_count(),
        tool_call_count: log.tool_call_count(),
        cumulative_usage: log.cumulative_usage(),
        cost_usd,
        cost_basis,
        cost_lane,
    }
}

// Convenience re-exports so callers can `use serve::discovery::*` and
// get the bits they need without reaching into protocol crate paths.
pub use mu_core::protocol::SessionInfo as PublicSessionInfo;

#[allow(dead_code)] // referenced by test scaffolding only today
fn _typecheck(_a: &EventActor) {}

#[cfg(test)]
mod tests {
    use super::*;
    use mu_core::protocol::{ApprovalDecision, ApprovalResolvedBy};

    /// mu-051 P8a: the log-derived status sees an open prompt, and stops
    /// seeing it once the prompt is settled.
    #[test]
    fn a_logged_prompt_is_awaiting_until_resolved() {
        let log = SessionEventLog::new("s");
        log.append(
            EventActor::System,
            EventPayload::SessionCreated {
                provider_kind: "faux".into(),
                model: "faux".into(),
                parent_session_id: None,
                branched_at_parent_event_id: None,
                usage_semantics: None,
            },
        );
        log.append(
            EventActor::User,
            EventPayload::UserMessage {
                content: "go".into(),
            },
        );
        log.append(
            EventActor::Agent,
            EventPayload::InputRequired {
                request_id: "ask-1".into(),
                tool_call_id: "tc-1".into(),
                tool_name: "bash".into(),
                arguments: serde_json::json!({}),
                summary: "bash({})".into(),
                expires_at_ms: None,
            },
        );
        assert_eq!(
            derive_status(&log),
            SessionStatusSummary::AwaitingInputRequired
        );
        log.append(
            EventActor::System,
            EventPayload::InputResolved {
                request_id: "ask-1".into(),
                decision: ApprovalDecision::Deny,
                by: ApprovalResolvedBy::Timeout,
            },
        );
        assert_ne!(
            derive_status(&log),
            SessionStatusSummary::AwaitingInputRequired
        );
    }
}
