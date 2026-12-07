//! Tool execution dispatch — gates (capability, retry, permission) + tool result collection.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Instant;

use tokio::sync::mpsc;

use crate::capability::CapabilityCheck;
use crate::protocol::{ApprovalDecision, ApprovalResolvedBy, AttentionReason};

use super::super::tool::{PermissionLevel, RetryPolicy, Tool, ToolResult};
use super::super::tool_call_cut;
use super::super::types::{AgentMessage, ToolCall};

use super::{AgentEvent, AgentInput, ApprovalPolicy, Outcome, PendingApprovals, SessionCapability};

/// Bounded sliding window of recent tool dispatches per ask. The
/// `Never` retry policy refuses dispatch on two conditions:
///   1. Exact-match: same (tool_name, arguments) in the window
///      previously errored.
///   2. Consecutive-error-streak: the last `RETRY_STREAK_LIMIT`
///      calls to this tool ALL errored — regardless of arguments.
///      Catches the "model trying variants of a rejected command"
///      pattern observed in the bash strict-mode live test
///      2026-05-10.
///
/// The same window backs the `ModelDecides` identical-error bound
/// (mu-rsvx7) and the mu-503qk identical-success loop guard.
pub const TOOL_HISTORY_WINDOW: usize = 8;
const RETRY_STREAK_LIMIT: usize = 3;

/// mu-503qk: loop guard. After this many consecutive byte-identical
/// SUCCESSFUL calls to the same tool, the next identical repeat is
/// refused. The retry gate above only watches errors, so a model
/// re-issuing an identical successful call looped unbounded (13,357
/// executions of one grep over ~20h, session e863711713132c5b) —
/// saturating the context with identical spans until every new prompt,
/// including cancels and direct questions, continued the pattern.
const IDENTICAL_SUCCESS_LIMIT: usize = 3;

/// mu-rsvx7: identical-error bound for tools whose retry policy is NOT
/// `Never`. The `Never` gates above don't run for `ModelDecides`, which
/// meant a byte-identical call could error-and-repeat unbounded — 23
/// identical `watch` submissions, each rejected by the same strict-mode
/// message, ran straight to the turn cap in the 2026-08-28 reflection
/// eval (session 9d7ad468d29b70f3). The bound is on CALL identity: the
/// error text may vary between attempts (panel finding, ci-aipr on
/// mu-rsvx7) — five straight failures of the byte-same call warrant a
/// strategy change regardless. ModelDecides still owes the model room
/// for judicious retry (transient failures, races), so this bound is
/// looser than `RETRY_STREAK_LIMIT`.
const MODEL_DECIDES_IDENTICAL_ERROR_LIMIT: usize = 5;

// The streak is computed over the bounded history window; a limit that
// doesn't fit inside it could never fire.
const _: () = assert!(MODEL_DECIDES_IDENTICAL_ERROR_LIMIT < TOOL_HISTORY_WINDOW);

/// Monotonic counter used to generate `request_id`s for
/// `InputRequired` prompts. Combined with the tool_call_id for
/// readability + uniqueness even across sessions.
static ASK_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// mu-051 P8b: resolves when an unanswered prompt is to be denied: at
/// `deadline`, or never (`None`, an interactive session that waits). A
/// deadline rather than a duration (P8c), so time spent sending the prompt
/// and the attention event counts against it and the `expires_at_ms` a
/// client is shown is the deadline this waits for. It is polled only once
/// those sends complete: if the event channel stalls past the deadline, the
/// deny fires when the sends finish, and an answer that arrived meanwhile
/// races it.
async fn deny_timer(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// mu-051 P8a: settle an approval prompt that the gate is abandoning
/// because the turn is ending (cancel, another input, channel closed).
/// The call is not run, so the decision is a deny.
async fn resolve_prompt(
    events: &mpsc::Sender<AgentEvent>,
    request_id: &str,
    by: ApprovalResolvedBy,
) {
    let _ = events
        .send(AgentEvent::InputResolved {
            request_id: request_id.to_string(),
            decision: ApprovalDecision::Deny,
            by,
        })
        .await;
}

#[derive(Debug, Default)]
pub(crate) struct ToolHistory {
    pub(crate) entries: VecDeque<ToolHistoryEntry>,
}

#[derive(Debug, Clone)]
pub(crate) struct ToolHistoryEntry {
    pub tool_name: String,
    pub arguments: serde_json::Value,
    pub is_error: bool,
    /// mu-hgg4v: hash of the RAW result content (pre-filter, pre-
    /// annotation), so byte-identical repeats of the same call can be
    /// detected and marked for the model.
    pub content_hash: u64,
}

impl ToolHistory {
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Record a completed dispatch. Drops the oldest if over capacity.
    pub fn record(
        &mut self,
        tool_name: String,
        arguments: serde_json::Value,
        is_error: bool,
        content_hash: u64,
    ) {
        self.entries.push_back(ToolHistoryEntry {
            tool_name,
            arguments,
            is_error,
            content_hash,
        });
        while self.entries.len() > TOOL_HISTORY_WINDOW {
            self.entries.pop_front();
        }
    }

    /// mu-hgg4v: length of the tail run of calls byte-identical to
    /// (tool_name, arguments) whose RAW result content also hashed
    /// identically. This is the repeat count the model cannot tally
    /// for itself — identical blocks blur together in attention — so
    /// the dispatcher surfaces it as an explicit annotation.
    pub(crate) fn identical_result_repeats(
        &self,
        tool_name: &str,
        arguments: &serde_json::Value,
        content_hash: u64,
    ) -> usize {
        self.entries
            .iter()
            .rev()
            .take_while(|e| {
                e.tool_name == tool_name
                    && &e.arguments == arguments
                    && e.content_hash == content_hash
            })
            .count()
    }

    /// Has a matching (tool_name, arguments) call in the window
    /// errored? Used by RetryPolicy::Never enforcement.
    pub(crate) fn errored_match(&self, tool_name: &str, arguments: &serde_json::Value) -> bool {
        self.entries
            .iter()
            .any(|e| e.is_error && e.tool_name == tool_name && &e.arguments == arguments)
    }

    /// mu-rsvx7: length of the tail run of calls byte-identical to
    /// (tool_name, arguments) in which EVERY entry errored. A matching
    /// call that succeeded breaks the streak — the call evidently can
    /// work, so further retries are judgment again. Any non-matching
    /// call also ends the run.
    pub(crate) fn identical_error_streak(
        &self,
        tool_name: &str,
        arguments: &serde_json::Value,
    ) -> usize {
        self.entries
            .iter()
            .rev()
            .take_while(|e| e.tool_name == tool_name && &e.arguments == arguments && e.is_error)
            .count()
    }

    /// mu-503qk: successes inside the tail run of calls byte-identical
    /// to (tool_name, arguments). The run spans matching entries
    /// regardless of error status — so the guard's own refusals (which
    /// record as errors with the same arguments) do NOT reset the
    /// count, and an armed guard stays armed until the model does
    /// something different. Any non-matching call ends the run: after a
    /// different action, one fresh identical re-run is allowed and the
    /// guard re-arms at the limit.
    pub(crate) fn identical_success_streak(
        &self,
        tool_name: &str,
        arguments: &serde_json::Value,
    ) -> usize {
        self.entries
            .iter()
            .rev()
            .take_while(|e| e.tool_name == tool_name && &e.arguments == arguments)
            .filter(|e| !e.is_error)
            .count()
    }

    /// Count consecutive errors for `tool_name` starting from the
    /// most recent entry. A non-error call breaks the streak; calls
    /// to other tools are skipped (not break, not count).
    pub(crate) fn consecutive_errors_for(&self, tool_name: &str) -> usize {
        let mut streak = 0;
        for e in self.entries.iter().rev() {
            if e.tool_name != tool_name {
                continue;
            }
            if e.is_error {
                streak += 1;
            } else {
                break;
            }
        }
        streak
    }
}

/// Best-effort extraction of a panic payload's message. Panics carry
/// `&str` or `String` in practice; anything else gets a placeholder.
pub(crate) fn panic_message(panic: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = panic.downcast_ref::<&str>() {
        (*s).to_owned()
    } else if let Some(s) = panic.downcast_ref::<String>() {
        s.clone()
    } else {
        "<non-string panic payload>".to_owned()
    }
}

fn now_unix_ms() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub(crate) enum ExecuteToolsExit {
    Completed {
        tool_messages: Vec<AgentMessage>,
        buffered: Vec<AgentInput>,
        /// mu-spk7: every executed call was an ends-turn tool (watch) and
        /// succeeded — complete the ask instead of re-invoking the model.
        all_ends_turn: bool,
        /// mu-ucjhg: `Some(last refusal text)` iff every call in this round
        /// was refused by the retry/loop guard (capability, validation, and
        /// permission refusals do not count). The loop tallies such rounds
        /// against `AgentConfig::max_guard_refusals`.
        guard_refused: Option<String>,
    },
    /// The current ask was narrow-cancelled while one or more assistant
    /// tool calls were outstanding. `tool_messages` contains synthetic
    /// is_error ToolResult messages for every unanswered call, so the
    /// durable log and in-memory history never retain a dangling function
    /// call (OpenAI/Codex rejects that shape on the next turn).
    OutstandingCancelled {
        reason: String,
        tool_messages: Vec<AgentMessage>,
        /// mu-htbz0: inputs drained off `input_rx` before the
        /// narrow-cancel arrived — driver inputs (UserMessage / watch /
        /// dialogue / mailbox) and lifecycle inputs (SwitchProvider /
        /// ClearContext / StartAutonomous / ScheduleWakeup) alike, exactly
        /// what the buffering arm accumulates. The caller requeues them so
        /// they apply after the abort — the cancel aborts the ask, not the
        /// inputs that arrived during it.
        buffered: Vec<AgentInput>,
    },
    /// The whole session was cancelled while tool calls were outstanding.
    /// We still return synthetic tool results for log/history hygiene before
    /// the outer loop terminates.
    Cancelled { tool_messages: Vec<AgentMessage> },
}

/// `cwd` is the dispatched tool's [`Tool::working_dir`] (mu-09z5y), read
/// before the gates: it is where the call runs if it runs. `None` for the
/// cancelled tombstones below, where no tool is looked up.
async fn emit_tool_call_started(
    events: &mpsc::Sender<AgentEvent>,
    call: &ToolCall,
    cwd: Option<std::path::PathBuf>,
) {
    let _ = events
        .send(AgentEvent::ToolCallStarted {
            tool_call_id: call.id.clone(),
            tool_name: call.name.clone(),
            arguments: call.arguments.clone().into(),
            cwd,
        })
        .await;
}

async fn finish_tool_call(
    events: &mpsc::Sender<AgentEvent>,
    history: &mut ToolHistory,
    tool_messages: &mut Vec<AgentMessage>,
    call: ToolCall,
    result: ToolResult,
    verbatim: bool,
) {
    // mu-hgg4v: hash the RAW content before any filtering or
    // annotation, so repeats compare like-with-like across turns.
    let content_hash = {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        result.content.hash(&mut h);
        h.finish()
    };
    let repeats =
        history.identical_result_repeats(&call.name, call.arguments.as_value(), content_hash);
    history.record(
        call.name.clone(),
        call.arguments.clone().into(),
        result.is_error,
        content_hash,
    );

    // mu-2e0h tier 1: deterministic ingestion hygiene (ANSI strip,
    // repeat collapse, line cap, dump truncation) applied ONCE,
    // here — so the provider context, the durable event log, and
    // the wire all carry the same content. Event-log-decides
    // depends on the log being the truth of what the model saw;
    // filtering only the context entry would silently diverge
    // them. Clean content passes through borrowed (no copy).
    // Tools that declare `verbatim_result` (read-like tools whose
    // output must stay byte-identical to disk for exact-match
    // editing) bypass the filter entirely.
    let mut content = if verbatim {
        result.content
    } else {
        match super::super::tool_result_filter::filter_tool_result(&result.content) {
            std::borrow::Cow::Borrowed(_) => result.content,
            std::borrow::Cow::Owned(filtered) => filtered,
        }
    };

    // mu-hgg4v: novelty annotation. Identical informative results are
    // as trajectory-inert as empty ones — the redirect signal is the
    // novelty DELTA, which the model cannot tally across identical
    // context blocks (the 2026-08-25 13k-call loop stacked identical
    // grep results with nothing marking the repetition). Surface the
    // repeat count as tokens the model conditions on, BEFORE the hard
    // guards have to fire. Verbatim tools are exempt: their output
    // must stay byte-identical to disk.
    if !verbatim && repeats >= 1 {
        use std::fmt::Write;
        let _ = write!(
            content,
            "\n\n[runtime note: this result is byte-identical to the previous {repeats} \
             result{} of this exact call. The content is already in your context — \
             re-running the same call adds no new information; change the approach \
             or move on.]",
            if repeats == 1 { "" } else { "s" },
        );
    }

    let _ = events
        .send(AgentEvent::ToolCallCompleted {
            tool_call_id: call.id.clone(),
            content: content.clone(),
            is_error: result.is_error,
        })
        .await;

    tool_messages.push(AgentMessage::ToolResult {
        call_id: call.id,
        content,
        is_error: result.is_error,
    });
}

fn cancelled_tool_result(
    call: &ToolCall,
    reason: &str,
    source: &str,
    already_running: bool,
) -> ToolResult {
    let state = if already_running {
        "cancelled before completion"
    } else {
        "not executed because the ask was cancelled"
    };
    ToolResult {
        content: format!("tool call `{}` {state} by {source}: {reason}", call.name),
        is_error: true,
    }
}

async fn cancel_current_and_remaining(
    events: &mpsc::Sender<AgentEvent>,
    history: &mut ToolHistory,
    tool_messages: &mut Vec<AgentMessage>,
    current: ToolCall,
    remaining: Vec<ToolCall>,
    reason: &str,
    source: &str,
) {
    finish_tool_call(
        events,
        history,
        tool_messages,
        current.clone(),
        cancelled_tool_result(&current, reason, source, true),
        false,
    )
    .await;

    for call in remaining {
        // The assistant message already contains this tool_call block; emit
        // a started+completed tombstone pair so live clients and the durable
        // log see an answered call rather than a silent gap. No tool is
        // looked up for these, so there is no working directory to record.
        emit_tool_call_started(events, &call, None).await;
        finish_tool_call(
            events,
            history,
            tool_messages,
            call.clone(),
            cancelled_tool_result(&call, reason, source, false),
            false,
        )
        .await;
    }
}

// One dispatch call needs the whole per-round context; bundling it into a
// struct would just move the same fields behind another name.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_execute_tools(
    tools: &[Arc<dyn Tool>],
    calls: Vec<ToolCall>,
    input_rx: &mut mpsc::Receiver<AgentInput>,
    events: &mpsc::Sender<AgentEvent>,
    history: &mut ToolHistory,
    pending_approvals: &PendingApprovals,
    // mu-051 P8b: what an approval prompt does when nobody answers, from
    // the session's declared approver (`AgentConfig::approval`).
    approval: ApprovalPolicy,
    capability: &SessionCapability,
    // mu-0x5i: `[index].discover_injection`. Gates the unknown-tool
    // near-miss suggestion below, which used to run unconditionally — so
    // an operator who turned the feature off still got half of it.
    discover_hints_enabled: bool,
) -> Result<ExecuteToolsExit, Outcome> {
    let mut buffered: Vec<AgentInput> = Vec::new();
    let mut tool_messages: Vec<AgentMessage> = Vec::new();
    let mut calls: VecDeque<ToolCall> = calls.into_iter().collect();
    // mu-spk7: true iff every executed call came from an ends-turn tool
    // (watch) AND succeeded — the caller then completes the ask instead
    // of re-invoking the model into the "end your turn" trap. Starts
    // true only when there are calls at all; any refusal, error, or
    // ordinary tool flips it off.
    let mut all_ends_turn = !calls.is_empty();
    // mu-ucjhg: true iff every call so far was refused by the retry/loop
    // guard; `last_guard_refusal` keeps the most recent refusal text for
    // the loop's stop message. Seeded like `all_ends_turn`.
    let mut all_guard_refused = !calls.is_empty();
    let mut last_guard_refusal: Option<String> = None;

    while let Some(call) = calls.pop_front() {
        let _ = events
            .send(AgentEvent::ProviderStatus {
                state: crate::protocol::ProviderStatusKind::ToolExecuting,
                started_at_unix_ms: now_unix_ms(),
                elapsed_ms: 0,
                bytes_received: None,
                tool_call_id: Some(call.id.clone()),
            })
            .await;
        let tool = tools.iter().find(|t| t.spec().name == call.name);
        emit_tool_call_started(events, &call, tool.and_then(|t| t.working_dir())).await;

        // mu-c9b2l: the provider marked this call's arguments as cut off
        // mid-stream. There is nothing to validate and nothing to run — the
        // arguments the model meant never arrived — so this outranks every
        // gate below, including the approval modal (asking a human to
        // approve a call that does not exist).
        let cut = tool_call_cut::detect(call.arguments.as_value());

        let capability_refusal_reason: Option<String> = {
            let cap = capability.lock();
            match cap.as_ref() {
                // A poisoned capability lock means a panic happened while the
                // session's authority was being read or changed. Dispatching
                // without the gate would be fail-open on every axis (tools,
                // expiry, budget, effects, grants); refuse and say why
                // (invariant 7).
                Err(_) => Some(
                    "session capability is unavailable (its lock was poisoned by an earlier \
                 panic); refusing to dispatch without a capability check"
                        .to_owned(),
                ),
                // A closure so the effects check can `return` its refusal early.
                Ok(c) => (|| match c.check_allow(&call.name) {
                    CapabilityCheck::Allowed => {
                        // mu-8stm.2 (1b): the STRUCTURED appropriateness gate
                        // (canonical successor to mu-n25a's linear ceiling). Check
                        // the tool's canonical Effects against the session's
                        // per-axis constraints via the SAME `disallowed_by`
                        // predicate the discovery surface uses (single source of
                        // truth), BEFORE the grant + permission gates so a
                        // `permission: Allow` tool cannot free-ride a restrictive
                        // posture (the SELF-CLASSIFIED-AUTHORITY bug class, mu-usfj).
                        // Unconstrained sessions (no ceiling) allow everything
                        // (back-compat). A missing tool falls through to the
                        // not-found path below. Unannotated effects fail closed —
                        // dormant today (`derived_effects()` is total over every
                        // dispatchable tool), it bites only a future unclassified
                        // dispatchable source.
                        //
                        // Use `derived_effects()` — the SAME projection discovery
                        // uses (including the grant->network/spend reach) — so the gate
                        // and `allowed_by_session` agree exactly, and a grant-gated
                        // tool can't slip its network/spend reach past a
                        // no-network/no-spend posture just because the grant is held.
                        // The required-grant gate below is an ADDITIONAL check, not a
                        // substitute for the posture (review: gpt-5.5).
                        if let Some(t) = tool.as_ref() {
                            let effects = t.spec().policy.derived_effects();
                            if let CapabilityCheck::DeniedInappropriate { reason } =
                                c.check_effects(Some(&effects))
                            {
                                return Some(reason);
                            }
                        }
                        let required_grant = tool
                            .as_ref()
                            .and_then(|t| t.spec().policy.required_grant.clone());
                        match required_grant {
                            Some(required) => match c.grants.iter().find(|g| g.name == required) {
                                None => Some(format!("missing required grant `{required}`")),
                                // A grant held WITH a narrowing policy: no tool can
                                // convey that policy to its runner yet, so running
                                // would materialize the un-narrowed grant. Refuse,
                                // and say why (invariant 7), rather than fail open.
                                Some(g) if g.policy.is_some() => Some(format!(
                                    "grant `{required}` is held with a narrowing policy that no \
                                 tool applies yet; grant it without a policy or wait for a \
                                 runner interface that conveys it"
                                )),
                                Some(_) => None,
                            },
                            None => None,
                        }
                    }
                    CapabilityCheck::DeniedToolNotAllowed => {
                        Some("tool not in session's capability".to_owned())
                    }
                    CapabilityCheck::DeniedExpired => {
                        Some("session capability has expired".to_owned())
                    }
                    CapabilityCheck::DeniedBudgetExhausted => {
                        Some("session capability's tool-call budget exhausted".to_owned())
                    }
                    CapabilityCheck::DeniedAutonomyDisallowed
                    | CapabilityCheck::DeniedSideEffectsExceeded { .. }
                    | CapabilityCheck::DeniedInappropriate { .. } => None,
                })(),
            }
        };

        let retry_refusal_reason: Option<&'static str> = match tool {
            Some(t) => match t.spec().policy.retry {
                RetryPolicy::Never => {
                    if history.errored_match(&call.name, call.arguments.as_value()) {
                        Some("exact-match retry of a previously-errored call")
                    } else if history.consecutive_errors_for(&call.name) >= RETRY_STREAK_LIMIT {
                        Some("error streak — the last several calls to this tool all errored")
                    } else {
                        None
                    }
                }
                // mu-rsvx7: ModelDecides trusts the model to retry
                // judiciously, but an exact-identical call erroring N
                // times running is a loop, not judgment — bound it.
                // Call identity only; the error text may vary between
                // attempts. (`UpTo` is reserved/unwired; give it the
                // same backstop rather than no gate.)
                RetryPolicy::ModelDecides | RetryPolicy::UpTo { .. } => {
                    if history.identical_error_streak(&call.name, call.arguments.as_value())
                        >= MODEL_DECIDES_IDENTICAL_ERROR_LIMIT
                    {
                        Some(
                            "this exact call has errored on every recent attempt — \
                             resubmitting it unchanged is not working; take a materially \
                             different action or report the obstacle",
                        )
                    } else {
                        None
                    }
                }
            },
            None => None,
        };

        // mu-503qk: loop guard — independent of RetryPolicy, which only
        // watches errors. An identical call that keeps SUCCEEDING yields
        // no new information; refusing the repeat is the only
        // model-agnostic way to break the pattern before it saturates
        // the context.
        let loop_refusal_streak: Option<usize> = match tool {
            Some(_) if capability_refusal_reason.is_none() && retry_refusal_reason.is_none() => {
                let streak =
                    history.identical_success_streak(&call.name, call.arguments.as_value());
                (streak >= IDENTICAL_SUCCESS_LIMIT).then_some(streak)
            }
            _ => None,
        };

        // mu-bkjr: argument-aware pre-flight check. Tools that reject
        // specific argument shapes (e.g. bash's allowlist) can fail the
        // call here, BEFORE the PermissionLevel::Ask gate dispatches a
        // session.input_required modal. Without this, the user would be
        // asked to approve a call that the tool will reject anyway.
        //
        // Only run when no higher-priority refusal applies — keeps the
        // refusal-reason ordering stable (capability > retry > validate >
        // permission-denied > execute).
        let validate_refusal_reason: Option<String> = if cut.is_none()
            && capability_refusal_reason.is_none()
            && retry_refusal_reason.is_none()
            && loop_refusal_streak.is_none()
        {
            tool.as_ref()
                .and_then(|t| t.validate(call.arguments.as_value()).err())
        } else {
            None
        };

        // mu-8stm.1: a no-approver / dropped-channel timeout produces a
        // refusal distinct from a human denial, so the model doesn't read
        // "fail-closed, no approver" as "the user said no".
        let mut permission_refusal_reason: Option<String> = None;
        let permission_decision = if cut.is_none()
            && retry_refusal_reason.is_none()
            && loop_refusal_streak.is_none()
            && validate_refusal_reason.is_none()
        {
            match tool.as_ref().map(|t| t.spec().policy.permission) {
                // mu-051 P8b: the session declared that nobody answers, so
                // no prompt is raised and the call is refused now, in words
                // a model can route around.
                Some(PermissionLevel::Ask) | Some(PermissionLevel::AskOnce)
                    if approval == ApprovalPolicy::Refuse =>
                {
                    permission_refusal_reason = Some(format!(
                        "tool `{}` requires approval and this session has no approver \
                         (approver: none) — refused without asking; this is NOT a human \
                         denial. Use a tool that needs no approval, or report that this \
                         step needs an operator.",
                        call.name
                    ));
                    Some(ApprovalDecision::Deny)
                }
                Some(PermissionLevel::Ask) | Some(PermissionLevel::AskOnce) => {
                    let request_id = format!(
                        "ask-{}-{}",
                        call.id,
                        ASK_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                    );
                    let (decision_tx, decision_rx) = tokio::sync::oneshot::channel();
                    if let Ok(mut pending) = pending_approvals.lock() {
                        pending.insert(request_id.clone(), decision_tx);
                    }
                    let summary = format!(
                        "{}({})",
                        call.name,
                        serde_json::to_string(&call.arguments).unwrap_or_else(|_| "?".into())
                    );
                    let deny_after_secs = match approval {
                        ApprovalPolicy::Interactive { deny_after_secs } => deny_after_secs,
                        ApprovalPolicy::Bounded { secs } => Some(secs),
                        // Refused above, before any prompt.
                        ApprovalPolicy::Refuse => Some(0),
                    };
                    // mu-051 P8c: one deadline, fixed now, for the timer and
                    // for what clients are told.
                    let deny_at = deny_after_secs.map(|secs| {
                        tokio::time::Instant::now() + std::time::Duration::from_secs(secs)
                    });
                    let expires_at_ms = deny_after_secs
                        .map(|secs| now_unix_ms().saturating_add(secs.saturating_mul(1000)));
                    let _ = events
                        .send(AgentEvent::InputRequired {
                            request_id: request_id.clone(),
                            tool_call_id: call.id.clone(),
                            tool_name: call.name.clone(),
                            arguments: call.arguments.clone().into(),
                            summary: summary.clone(),
                            expires_at_ms,
                        })
                        .await;
                    // mu-051 P8b: an interactive session tells the operator
                    // it is waiting on them rather than timing them out.
                    if matches!(approval, ApprovalPolicy::Interactive { .. }) {
                        let _ = events
                            .send(AgentEvent::Attention {
                                reason: AttentionReason::Approval,
                                summary: format!("approval needed: {summary}"),
                                request_id: Some(request_id.clone()),
                            })
                            .await;
                    }
                    let (decision, by) = tokio::select! {
                        d = decision_rx => match d {
                            Ok(decision) => (decision, ApprovalResolvedBy::Client),
                            // The pending entry went away unanswered.
                            Err(_) => (ApprovalDecision::Deny, ApprovalResolvedBy::Closed),
                        },
                        _ = deny_timer(deny_at) => {
                            // No approver responded in time — fail closed.
                            // Drop the pending entry so a late responder
                            // can't fire a stale oneshot.
                            if let Ok(mut pending) = pending_approvals.lock() {
                                pending.remove(&request_id);
                            }
                            let secs = deny_after_secs.unwrap_or_default();
                            permission_refusal_reason = Some(match approval {
                                ApprovalPolicy::Interactive { .. } => format!(
                                    "tool `{}` required approval and nobody answered within \
                                     {secs}s, this session's deny_after_secs — denied; this is \
                                     NOT a human denial.",
                                    call.name
                                ),
                                _ => format!(
                                    "tool `{}` required approval but no approver responded \
                                     within {secs}s — denied (fail-closed). This session did \
                                     not declare an approver ([session] approval_timeout_secs); \
                                     this is NOT a human denial. Classify the tool/server \
                                     (side_effects) or start the session with an interactive \
                                     approver.",
                                    call.name
                                ),
                            });
                            (ApprovalDecision::Deny, ApprovalResolvedBy::Timeout)
                        }
                        input_opt = input_rx.recv() => match input_opt {
                            Some(AgentInput::Cancel) => {
                                if let Ok(mut pending) = pending_approvals.lock() {
                                    pending.remove(&request_id);
                                }
                                resolve_prompt(events, &request_id, ApprovalResolvedBy::Cancelled).await;
                                let reason = "session cancelled while awaiting tool approval";
                                let remaining = calls.drain(..).collect();
                                cancel_current_and_remaining(
                                    events,
                                    history,
                                    &mut tool_messages,
                                    call.clone(),
                                    remaining,
                                    reason,
                                    "session.cancel",
                                )
                                .await;
                                return Ok(ExecuteToolsExit::Cancelled { tool_messages });
                            }
                            Some(AgentInput::CancelOutstanding { reason }) => {
                                if let Ok(mut pending) = pending_approvals.lock() {
                                    pending.remove(&request_id);
                                }
                                resolve_prompt(events, &request_id, ApprovalResolvedBy::Cancelled).await;
                                let remaining = calls.drain(..).collect();
                                cancel_current_and_remaining(
                                    events,
                                    history,
                                    &mut tool_messages,
                                    call.clone(),
                                    remaining,
                                    &reason,
                                    "session.cancel_outstanding",
                                )
                                .await;
                                return Ok(ExecuteToolsExit::OutstandingCancelled {
                                    reason,
                                    tool_messages,
                                    buffered,
                                });
                            }
                            Some(AgentInput::UserMessage(..))
                            | Some(AgentInput::StartAutonomous { .. })
                            | Some(AgentInput::ScheduleWakeup { .. })
                            | Some(AgentInput::SwitchProvider { .. })
                            | Some(AgentInput::WatchCompleted { .. })
                            | Some(AgentInput::DialogueMessage { .. })
                            | Some(AgentInput::MailboxMessage { .. })
                            | Some(AgentInput::ClearContext { .. }) => {
                                if let Ok(mut pending) = pending_approvals.lock() {
                                    pending.remove(&request_id);
                                }
                                resolve_prompt(events, &request_id, ApprovalResolvedBy::Interrupted).await;
                                let reason = "tool approval interrupted by another session input";
                                let remaining = calls.drain(..).collect();
                                cancel_current_and_remaining(
                                    events,
                                    history,
                                    &mut tool_messages,
                                    call.clone(),
                                    remaining,
                                    reason,
                                    "agent loop",
                                )
                                .await;
                                return Ok(ExecuteToolsExit::Cancelled { tool_messages });
                            }
                            None => {
                                if let Ok(mut pending) = pending_approvals.lock() {
                                    pending.remove(&request_id);
                                }
                                resolve_prompt(events, &request_id, ApprovalResolvedBy::Closed).await;
                                let reason = "input channel closed while awaiting tool approval";
                                let remaining = calls.drain(..).collect();
                                cancel_current_and_remaining(
                                    events,
                                    history,
                                    &mut tool_messages,
                                    call.clone(),
                                    remaining,
                                    reason,
                                    "session shutdown",
                                )
                                .await;
                                return Ok(ExecuteToolsExit::Cancelled { tool_messages });
                            }
                        },
                    };
                    let _ = events
                        .send(AgentEvent::InputResolved {
                            request_id,
                            decision,
                            by,
                        })
                        .await;
                    Some(decision)
                }
                Some(PermissionLevel::Deny) => Some(ApprovalDecision::Deny),
                _ => None,
            }
        } else {
            None
        };

        let permission_denied = matches!(permission_decision, Some(ApprovalDecision::Deny));

        // mu-ucjhg: a retry/loop-guard refusal, as distinct from the
        // capability refusal that takes precedence over both below.
        //
        // mu-c9b2l: a cut call counts as one. It is refused and not executed,
        // exactly like a guard refusal, and the identical-argument guards can
        // never catch it — the marker carries the byte count reached, which
        // varies per attempt. Left out of the tally, a round of nothing but
        // cut calls RESET `consecutive_guard_refused_rounds`, so a model
        // reissuing oversized calls paid a round trip each time with nothing
        // to end the ask.
        let guard_refused = if cut.is_some() {
            true
        } else {
            capability_refusal_reason.is_none()
                && (loop_refusal_streak.is_some() || retry_refusal_reason.is_some())
        };

        let result = if let Some(cut) = cut {
            // mu-c9b2l: answer with the fact the model cannot observe — its
            // call was cut, and how big it got — instead of dispatching the
            // empty object a truncated JSON used to decay into. The result
            // reaches the durable log through `finish_tool_call` like any
            // other tool result (invariant 1).
            let msg = tool_call_cut::refusal_text(&call.name, &cut);
            let _ = events
                .send(AgentEvent::Callout {
                    category: "warning".to_owned(),
                    title: "tool call cut off".to_owned(),
                    body: serde_json::json!({
                        "tool": call.name,
                        "argument_bytes": cut.bytes,
                        "cause": cut.cause.as_str(),
                        // The cap in force, so a byte_cap cut reads without a
                        // config lookup.
                        "cap": cut.cap,
                    }),
                    theme: Some("warning".to_owned()),
                    context_refs: vec!["bead:mu-c9b2l".to_owned()],
                })
                .await;
            ToolResult {
                content: msg,
                is_error: true,
            }
        } else if let Some(cap_reason) = capability_refusal_reason {
            // mu-spk7: cause-neutral phrasing. The old text asserted "this
            // session has been delegated a narrower scope than the root"
            // unconditionally — false and misleading on a ROOT session that
            // simply wasn't launched with the tool (observed: a bare
            // `mu ask` session was told to ask the user to "widen scope"
            // for a tool that was never in its launch set).
            let msg = format!(
                "runtime refused: tool `{}` blocked by session capability ({cap_reason}). \
                 The tool is not in this session's granted set — either the session \
                 was not launched with it, or a delegation narrowed the scope. Call \
                 `discover` with your intent to find a granted alternative, ask the \
                 user to widen scope, or report the obstacle.",
                call.name
            );
            let _ = events
                .send(AgentEvent::Callout {
                    category: "warning".to_owned(),
                    title: format!("capability refused {}", call.name),
                    body: serde_json::json!({
                        "tool": call.name,
                        "reason": cap_reason,
                    }),
                    theme: Some("warning".to_owned()),
                    context_refs: vec!["spec:capability-delegation".to_owned()],
                })
                .await;
            ToolResult {
                content: msg,
                is_error: true,
            }
        } else if let Some(streak) = loop_refusal_streak {
            let msg = format!(
                "runtime refused: loop guard. This exact `{}` call already succeeded \
                 {streak} consecutive times with identical arguments — its result is \
                 unchanged and re-running it produces no new information. Use the \
                 output you already have, take a materially different action, or \
                 report to the user what you are stuck on.",
                call.name
            );
            let _ = events
                .send(AgentEvent::Callout {
                    category: "warning".to_owned(),
                    title: format!("loop guard refused {}", call.name),
                    body: serde_json::json!({
                        "tool": call.name,
                        "arguments": call.arguments,
                        "identical_successes": streak,
                    }),
                    theme: Some("warning".to_owned()),
                    context_refs: vec![],
                })
                .await;
            ToolResult {
                content: msg,
                is_error: true,
            }
        } else if let Some(reason) = retry_refusal_reason {
            let msg = format!(
                "runtime refused: tool `{}` blocked by the retry guard ({reason}). \
                 Do not retry with variants of the same approach. Switch tools, \
                 change strategy materially, or report the obstacle to the user.",
                call.name
            );
            let _ = events
                .send(AgentEvent::Callout {
                    category: "warning".to_owned(),
                    title: format!("retry refused for {}", call.name),
                    body: serde_json::json!({
                        "tool": call.name,
                        "arguments": call.arguments,
                        "reason": reason,
                    }),
                    theme: Some("warning".to_owned()),
                    context_refs: vec!["spec:capability-delegation".to_owned()],
                })
                .await;
            ToolResult {
                content: msg,
                is_error: true,
            }
        } else if let Some(reason) = validate_refusal_reason {
            // mu-bkjr: tool's pre-flight check rejected the arguments.
            // No InputRequired was dispatched — the user was never asked
            // to approve a call that would fail. The reason string is
            // already user-facing (e.g. bash's allowlist message).
            ToolResult {
                content: reason,
                is_error: true,
            }
        } else if let Some(reason) = permission_refusal_reason {
            // mu-8stm.1: bounded approval gate timed out (no approver /
            // dropped channel) — fail closed, loudly, distinct from a human
            // denial so the model treats it as an obstacle to route around,
            // not a "the user said no".
            ToolResult {
                content: reason,
                is_error: true,
            }
        } else if permission_denied {
            ToolResult {
                content: format!(
                    "tool `{}` denied by user via session.respond_to_input_required",
                    call.name
                ),
                is_error: true,
            }
        } else {
            if let Ok(mut cap) = capability.lock() {
                cap.consume_tool_call();
            }
            match tool {
                Some(t) => {
                    let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
                    // mu-mu-solo-loop-terminate-5ek5: tool futures are
                    // awaited IN the loop task, so before this wrap a
                    // panicking tool unwound the whole agent loop —
                    // the input channel closed and every later ask
                    // got "session loop has terminated" (the 2026-06-07
                    // incident class). spawn_blocking-based tools were
                    // already isolated (panic → JoinError → error
                    // result); this extends the same contract to the
                    // async path: a panic is an is_error ToolResult,
                    // never a loop-killing condition.
                    use futures::FutureExt as _;
                    let tool_name_for_panic = call.name.clone();
                    let mut execute_fut = Box::pin(
                        std::panic::AssertUnwindSafe(
                            t.execute(call.arguments.clone().into(), cancel_rx),
                        )
                        .catch_unwind()
                        .map(move |res| {
                            res.unwrap_or_else(|panic| ToolResult {
                                content: format!(
                                    "tool `{tool_name_for_panic}` panicked: {}",
                                    panic_message(panic.as_ref())
                                ),
                                is_error: true,
                            })
                        }),
                    );

                    let tool_call_started_at = Instant::now();
                    let tool_state_started_unix_ms = now_unix_ms();
                    let mut tool_tick =
                        tokio::time::interval(std::time::Duration::from_millis(1000));
                    tool_tick.tick().await;

                    let mut input_drained_local = false;
                    loop {
                        tokio::select! {
                                result = &mut execute_fut => break result,
                                input_opt = async {
                                    if input_drained_local {
                                        std::future::pending::<Option<AgentInput>>().await
                                    } else {
                                        input_rx.recv().await
                                    }
                                } => match input_opt {
                                    Some(AgentInput::Cancel) => {
                                        let _ = cancel_tx.send(());
                                        let reason = "session cancelled while tool was executing";
                                        let remaining = calls.drain(..).collect();
                                        cancel_current_and_remaining(
                                            events,
                                            history,
                                            &mut tool_messages,
                                            call.clone(),
                                            remaining,
                                            reason,
                                            "session.cancel",
                                        )
                                        .await;
                                        return Ok(ExecuteToolsExit::Cancelled { tool_messages });
                                    }
                                    Some(AgentInput::CancelOutstanding { reason }) => {
                                        let _ = cancel_tx.send(());
                                        let remaining = calls.drain(..).collect();
                                        cancel_current_and_remaining(
                                            events,
                                            history,
                                            &mut tool_messages,
                                            call.clone(),
                                            remaining,
                                            &reason,
                                            "session.cancel_outstanding",
                                        )
                                        .await;
                                        return Ok(ExecuteToolsExit::OutstandingCancelled {
                                            reason,
                                            tool_messages,
                                            buffered,
                                        });
                                    }
                                    Some(input @ AgentInput::UserMessage(..))
                                    | Some(input @ AgentInput::StartAutonomous { .. })
                                    | Some(input @ AgentInput::ScheduleWakeup { .. })
                                    | Some(input @ AgentInput::SwitchProvider { .. })
                                    | Some(input @ AgentInput::WatchCompleted { .. })
                                    | Some(input @ AgentInput::DialogueMessage { .. })
                                    | Some(input @ AgentInput::MailboxMessage { .. })
                        | Some(input @ AgentInput::ClearContext { .. }) => {
                                        buffered.push(input);
                                    }
                                    None => {
                                        input_drained_local = true;
                                    }
                                },
                                _ = tool_tick.tick() => {
                                    let elapsed_ms =
                                        tool_call_started_at.elapsed().as_millis() as u64;
                                    let _ = events
                                        .send(AgentEvent::ProviderStatus {
                                            state: crate::protocol::ProviderStatusKind::ToolExecuting,
                                            started_at_unix_ms: tool_state_started_unix_ms,
                                            elapsed_ms,
                                            bytes_received: None,
                                            tool_call_id: Some(call.id.clone()),
                                        })
                                        .await;
                                }
                            }
                    }
                }
                // mu-uz0n layer 2: the moment the model invents a tool
                // name is the one moment it's receptive to discovery —
                // rank the bad name against the real surface and name
                // the near-misses in the error itself. mu-0x5i: gated on
                // the same flag as layer 1, so "off" means off.
                None => ToolResult {
                    content: match discover_hints_enabled
                        .then(|| {
                            crate::context::capability_hints::suggest_for_unknown_tool(
                                tools, &call.name,
                            )
                        })
                        .flatten()
                    {
                        Some(near) => format!(
                            "tool not found: {}. closest available: {near} — \
                             call `discover` with your intent for the full ranked list",
                            call.name
                        ),
                        None => format!("tool not found: {}", call.name),
                    },
                    is_error: true,
                },
            }
        };

        let verbatim = tool.map(|t| t.spec().verbatim_result).unwrap_or(false);
        all_ends_turn &= !result.is_error
            && tool
                .map(|t| t.spec().policy.ends_turn_on_success)
                .unwrap_or(false);
        all_guard_refused &= guard_refused;
        if guard_refused {
            last_guard_refusal = Some(result.content.clone());
        }
        finish_tool_call(events, history, &mut tool_messages, call, result, verbatim).await;
    }

    Ok(ExecuteToolsExit::Completed {
        tool_messages,
        buffered,
        all_ends_turn,
        guard_refused: all_guard_refused.then_some(last_guard_refusal).flatten(),
    })
}
