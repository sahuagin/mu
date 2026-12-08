//! Session-domain request handlers (session.*, autonomy-related).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::Value;

use std::path::PathBuf;

use mu_core::agent::{
    AgentConfig, AgentInput, AgentLoop, AgentMessage, ApprovalPolicy, SpawnArgs, Tool,
};
use mu_core::capability::Capability;
use mu_core::context::capability_hints::LiveHintConfig;
use mu_core::context::rope::SpanText;
use mu_core::context::CacheTtl;
use mu_core::context::{ProjectContext, RecalledItem};
use mu_core::event_log::{EventActor, EventPayload, SessionEvent, SessionEventLog};
use mu_core::protocol::{
    Approver, AskSessionRequest, AskSessionResponse, CancelOutstandingRequest,
    CancelOutstandingResponse, CancelSessionRequest, CancelSessionResponse, CloseSessionRequest,
    CloseSessionResponse, ConfigApplied, ConfigRejected, CreateSessionRequest,
    CreateSessionResponse, DelegateSessionRequest, DelegateSessionResponse, GetConfigRequest,
    GetConfigResponse, PingResponse, ProviderSelector, Request, RespondToInputRequiredRequest,
    RespondToInputRequiredResponse, Response, ScheduleWakeupRequest, ScheduleWakeupResponse,
    SessionApprovalsListRequest, SessionApprovalsListResponse, SessionEventsRequest,
    SessionEventsResponse, SessionJoinRequest, SessionJoinResponse, SessionListRequest,
    SessionListResponse, SessionStatsRequest, SessionStatsResponse, SetConfigRequest,
    SetConfigResponse, SetRouteRequest, SetRouteResponse, SpawnWorkerRequest, SpawnWorkerResponse,
    StartAutonomousRequest, StartAutonomousResponse,
};
use mu_core::transport::{codes, err_response, ok_response, NotificationWriter};

use crate::serve::daemon_info::DaemonInfo;
use crate::serve::discovery::SessionDiscovery;
use crate::serve::factory::ProviderFactory;
use crate::serve::forwarder::{forward_events, ForwarderLiveState};
use crate::serve::sessions::{AutonomyClaimError, Sessions};

use super::{ok_or_respond, some_or_respond, to_value_or_null};

pub fn handle_ping(request: Request<Value>) -> Response<Value> {
    let resp = PingResponse {
        pong: true,
        server_version: env!("CARGO_PKG_VERSION").into(),
    };
    ok_response(request.id, to_value_or_null(resp))
}

pub fn handle_create_session(
    request: Request<Value>,
    notif: NotificationWriter,
    sessions: Sessions,
    factory: ProviderFactory,
    tools: Arc<Vec<Arc<dyn Tool>>>,
    skills: Arc<Vec<mu_core::skill::loader::LoadedSkill>>,
    daemon_info: DaemonInfo,
) -> Response<Value> {
    let params: CreateSessionRequest = ok_or_respond!(
        serde_json::from_value(request.params.clone()),
        request.id,
        codes::INVALID_PARAMS,
        "create_session: invalid params"
    );

    // mu-7e21: root capability, with autonomy granted IFF the client
    // asked at creation. INV-1 holds: `Capability::root()` itself stays
    // autonomy-Disallowed; the grant rides the operator's create call,
    // never anything the model can reach (attenuation is intersect-only
    // and no agent-facing surface writes capability).
    let mut capability = Capability::root();
    if params.tool_free {
        capability.allowed_tools = Some(HashSet::new());
    }
    if let Some(autonomy) = params.autonomy {
        capability.autonomy = autonomy;
    }
    // mu-n25a: side-effects ceiling, same plumbing as the autonomy grant.
    // None → root stays unrestricted (back-compat); Some(x) caps the
    // session so any tool declaring side-effects above `x` is refused at
    // the dispatch choke point regardless of its permission level.
    if let Some(max_side_effects) = params.max_side_effects {
        capability.max_side_effects = Some(max_side_effects);
    }
    // mu-59hmw: operator-supplied grants, same plumbing as the autonomy
    // grant. Root holds none; this is the only way a root session gains
    // one, and a conflicting pair (same name, different policies) refuses
    // the session rather than keeping either.
    if let Some(grants) = params.grants {
        match mu_core::capability::Grant::try_from_iter(grants) {
            Ok(set) => capability.grants = set,
            Err(e) => {
                return err_response(
                    request.id,
                    codes::INVALID_PARAMS,
                    format!("create_session: {e}"),
                )
            }
        }
    }

    let approval = match resolve_approval(
        params.approver,
        params.deny_after_secs,
        &daemon_info.config().session,
    ) {
        Ok(approval) => approval,
        Err(e) => {
            return err_response(
                request.id,
                codes::INVALID_PARAMS,
                format!("create_session: {e}"),
            )
        }
    };

    let sessions_for_response = sessions.clone();
    match build_and_register_session(BuildSessionRequest {
        selector: &params.provider,
        system_prompt: params.system_prompt, // mu-n48
        cwd: params.cwd,                     // mu-phl v0 / mu-045
        client: params.client,               // mu-051 P2
        parent_session_id: None,             // no parent — this is a root session
        branched_at_parent_event_id: None,
        capability, // root: unrestricted except launch tool grant applied below
        root_launch_tool_capability: true,
        seed_messages: Vec::new(), // mu-mh4: fresh session starts empty
        seed_events: Vec::new(),   // mu-mh4: fresh session has no seed events
        cache_ttl: params.cache_ttl.unwrap_or_default(), // mu-f1a0
        max_turns: params.max_turns, // mu-779s: per-session cap override
        effort: params.effort,     // mu-vcbm: launch-time effort default
        spend_ceiling: params.spend_ceiling, // mu-048: `mu ask --max-usd`
        spend_carried: None,
        role: params.role, // mu-049: the role the model was chosen from
        role_inherited: false,
        capped_routes: Vec::new(),
        approval, // mu-051 P8b
        notif,
        sessions,
        factory,
        tools,
        skills,
        daemon_info: &daemon_info,
    }) {
        Ok(session_id) => {
            // mu-049: a role armed short is said to the caller, not only
            // logged (invariant 7)
            let fallback_unrunnable = sessions_for_response
                .event_log(&session_id)
                .map(|log| log.fallback_unrunnable())
                .unwrap_or_default();
            let resp = CreateSessionResponse {
                session_id,
                fallback_unrunnable,
            };
            ok_response(request.id, to_value_or_null(resp))
        }
        Err(e) => err_response(
            request.id,
            codes::INVALID_PARAMS,
            format!("create_session: {e}"),
        ),
    }
}

pub fn handle_delegate_session(
    request: Request<Value>,
    notif: NotificationWriter,
    sessions: Sessions,
    factory: ProviderFactory,
    tools: Arc<Vec<Arc<dyn Tool>>>,
    skills: Arc<Vec<mu_core::skill::loader::LoadedSkill>>,
    daemon_info: DaemonInfo,
) -> Response<Value> {
    let params: DelegateSessionRequest = ok_or_respond!(
        serde_json::from_value(request.params.clone()),
        request.id,
        codes::INVALID_PARAMS,
        "session.delegate: invalid params"
    );

    // Verify the parent session exists, and snapshot its current
    // capability so we can attenuate it for the child (mu-033).
    let parent_cap_handle = some_or_respond!(
        sessions.capability(&params.parent_session_id),
        request.id,
        codes::INVALID_PARAMS,
        format!(
            "session.delegate: parent session not found: {}",
            params.parent_session_id
        )
    );

    // Compute child capability = parent ∩ requested attenuations.
    // If the request didn't supply attenuations, the child inherits
    // the parent's capability unchanged.
    let child_capability = {
        let parent_cap = parent_cap_handle
            .lock()
            .map(|c| c.clone())
            .unwrap_or_else(|_| Capability::root());
        match &params.attenuations {
            Some(attn) => parent_cap.attenuate(attn),
            None => parent_cap,
        }
    };

    match build_and_register_session(BuildSessionRequest {
        selector: &params.provider,
        system_prompt: None, // mu-n48: delegate sessions inherit (no override yet)
        cwd: params.cwd,     // mu-phl v0 / mu-045
        client: None,        // a delegate is known by its parent
        parent_session_id: Some(params.parent_session_id.clone()),
        branched_at_parent_event_id: params.branched_at_parent_event_id,
        capability: child_capability,
        root_launch_tool_capability: false,
        // mu-mh4: delegate sessions still start empty (the branch id is
        // recorded for audit). session.resume is the path that seeds a
        // continuation history; delegate-with-seed is future work.
        seed_messages: Vec::new(),
        seed_events: Vec::new(), // mu-mh4: delegate sessions have no seed events
        // mu-f1a0: delegated workers are PINNED to the 5m tier
        // regardless of the parent's — they run gap-free tool loops,
        // so the 1h tier's 2x write premium is pure cost (operator
        // requirement, bead body).
        cache_ttl: CacheTtl::FiveMinutes,
        max_turns: None, // delegate sessions inherit the cap from the parent
        role: None,      // mu-049: a delegate is not armed with a role
        role_inherited: false,
        capped_routes: Vec::new(),
        effort: None, // mu-vcbm: delegates use the provider default
        // mu-048: a delegate is a new session — the `[spend]` default
        // applies; the parent's figure does not carry (spec mu-048)
        spend_ceiling: None,
        spend_carried: None,
        // mu-051 P8b: a delegate declares no approver (yet), so its
        // prompts keep the bounded deny from `[session]`.
        approval: ApprovalPolicy::Bounded {
            secs: daemon_info.config().session.approval_timeout_secs,
        },
        notif,
        sessions,
        factory,
        tools,
        skills,
        daemon_info: &daemon_info,
    }) {
        Ok(child_session_id) => {
            let resp = DelegateSessionResponse { child_session_id };
            ok_response(request.id, to_value_or_null(resp))
        }
        Err(e) => err_response(
            request.id,
            codes::INVALID_PARAMS,
            format!("session.delegate: {e}"),
        ),
    }
}

/// mu-mh4: `session.resume` — STRICT fork-at-tail resume.
///
/// Resolves the predecessor by its exact daemon/session pair. A local daemon
/// may satisfy the lookup from memory; otherwise the handler reads exactly
/// `<events_dir>/<daemon>/<session>.jsonl`, never the collision-prone bare-id
/// lookup. It then projects the log to its last clean boundary via
/// [`mu_core::agent::continuation::project_strict`], and — only if the
/// log is CLEAN — births a fresh live session parented on the dead one,
/// seeded with the continuation history. A ragged log is REFUSED with a
/// precise diagnosis and left untouched; it is never silently truncated.
/// [`handle_recover_session`] is the recovery path.
///
/// The resumed session's capability depends on the resume path:
/// - **Same-daemon warm** (predecessor's live capability present): the
///   predecessor's capability ∩ any requested attenuations (intersection-only
///   — resume can only narrow).
/// - **Same-daemon cold** (predecessor's live capability gone): FAILS CLOSED
///   to the most-restrictive baseline ([`Capability::read_only`]) (mu-mh4).
/// - **Cross-daemon without opt-in** (`grant_launch_capability = false`, the
///   default): FAILS CLOSED to [`Capability::read_only`] (mu-mh4).
/// - **Cross-daemon with opt-in** (`grant_launch_capability = true`): grants
///   the launch capability (root + the daemon's launch tool grant). The
///   caller (mu-solo `--resume`, `mu resume`) asserts the resuming daemon is
///   the launch authority. The `autonomy` field is granted DIRECTLY on the
///   launch capability (like `create_session` does), NOT via attenuation.
///   `max_side_effects` is forwarded as an attenuation (narrowing-only).
///
/// Capability persistence (mu-nqn5) is the real fix for the cold case; until
/// then, the fail-closed floor preserves the mu-mh4 invariant.
pub fn handle_resume_session(
    request: Request<Value>,
    notif: NotificationWriter,
    sessions: Sessions,
    factory: ProviderFactory,
    tools: Arc<Vec<Arc<dyn Tool>>>,
    skills: Arc<Vec<mu_core::skill::loader::LoadedSkill>>,
    daemon_info: DaemonInfo,
) -> Response<Value> {
    use mu_core::protocol::{ResumeSessionRequest, ResumeSessionResponse, SessionRef};

    let params: ResumeSessionRequest = ok_or_respond!(
        serde_json::from_value(request.params.clone()),
        request.id,
        codes::INVALID_PARAMS,
        "session.resume: invalid params"
    );

    // Parse the session ref (daemon:session or mu:<daemon>/<session>).
    let parsed = ok_or_respond!(
        SessionRef::parse(&params.session_ref),
        request.id,
        codes::INVALID_PARAMS,
        "session.resume"
    );

    // Resolve the exact daemon/session pair. Resume must not use the generic
    // bare-id lookup: session-N values collide across daemon generations.
    let predecessor_log = some_or_respond!(
        if parsed.daemon == daemon_info.daemon_id() {
            sessions.active_event_log(&parsed.session).or_else(|| {
                if daemon_info.events_dir().is_none() {
                    // Explicitly ephemeral daemons have no cross-daemon disk
                    // cache; allow their in-memory rehydrated test fixtures.
                    sessions.event_log_in_memory(&parsed.session)
                } else {
                    sessions.event_log_for_daemon(&parsed.daemon, &parsed.session)
                }
            })
        } else {
            sessions.event_log_for_daemon(&parsed.daemon, &parsed.session)
        },
        request.id,
        codes::INVALID_PARAMS,
        format!(
            "session.resume: predecessor session not found: {} \
             (looked up `{}`; is the daemon's events dir the one that holds it?)",
            parsed.to_canonical(),
            parsed.session
        )
    );

    // STRICT continuation projection. A ragged log is refused with a
    // diagnosis naming the damage; `session.recover` forks past it.
    let events = predecessor_log.snapshot();
    let continuation = match mu_core::agent::continuation::project_strict(&events) {
        Ok(c) => c,
        Err(e) => {
            let recovery = match &e {
                mu_core::agent::continuation::ContinuationError::MissingContinuationSeed {
                    ..
                } => "This legacy head cannot prove the history it inherited; it was not modified. `mu recover` with `--predecessor <daemon>:<session>` naming the log it forked from rebuilds that history and keeps this head's own turns.",
                mu_core::agent::continuation::ContinuationError::RaggedTail { .. } => "The log was not modified. `mu recover` diagnoses it, and `mu recover --apply` births a new head forked at the last clean boundary (`--close-calls` keeps the cut-off turn and closes its open tool calls).",
                mu_core::agent::continuation::ContinuationError::Empty => "The selected log contains no resumable events.",
                mu_core::agent::continuation::ContinuationError::NoCleanBoundary { .. } => "No provider-sendable boundary exists in the selected log; it was not modified.",
                mu_core::agent::continuation::ContinuationError::InvalidContinuationSeed { .. } => "The inherited-history record is malformed or misplaced; the selected log was not modified.",
            };
            return err_response(
                request.id,
                codes::INVALID_PARAMS,
                format!("session.resume refused: {e}. {recovery}"),
            );
        }
    };

    let branched_at_event_id = continuation.fork_event_id;
    let seeded_message_count = continuation.messages.len();
    let predecessor_session_id = parsed.session.clone();
    let born = birth_head(
        params,
        &parsed,
        &predecessor_log,
        continuation,
        notif,
        sessions,
        factory,
        tools,
        skills,
        &daemon_info,
    );
    let (session_id, fallback_unrunnable) = match born {
        Ok(born) => born,
        Err(e) => return birth_error(request.id, "session.resume", e),
    };
    let resp = ResumeSessionResponse {
        session_id,
        predecessor_session_id,
        branched_at_event_id,
        seeded_message_count,
        fallback_unrunnable,
    };
    ok_response(request.id, to_value_or_null(resp))
}

/// mu-resume-recover-cli-epfx: `session.recover` — resume a log
/// `session.resume` refuses.
///
/// Reads exactly `<events_dir>/<daemon>/<session>.jsonl`, refuses a log
/// with unreadable lines in its middle (events are missing; no history over
/// a gap is trustworthy), and plans with [`mu_core::agent::plan_recovery`].
/// A diagnosis stops there. `apply` births the head through [`birth_head`],
/// forked at the plan's clean boundary, so the capability rules are
/// resume's. The recovered log is only ever read: the head inherits it up
/// to the fork and writes nothing but its own log, so recovering a log
/// another daemon is still appending to is as harmless as resuming it.
///
/// Refusals carry `data.kind`: `not_found`, `unreadable`, `missing_lines`,
/// `predecessor_required`, `predecessor_not_needed`,
/// `predecessor_mismatch`, `predecessor_unusable`, `unrecoverable`,
/// `unsound_plan`, `head_not_born`.
pub async fn handle_recover_session(
    request: Request<Value>,
    notif: NotificationWriter,
    sessions: Sessions,
    factory: ProviderFactory,
    tools: Arc<Vec<Arc<dyn Tool>>>,
    skills: Arc<Vec<mu_core::skill::loader::LoadedSkill>>,
    daemon_info: DaemonInfo,
) -> Response<Value> {
    use mu_core::agent::{plan_recovery, DanglingCalls, RecoveryError};
    use mu_core::protocol::{RecoverSessionRequest, RecoverSessionResponse, SessionRef};

    const METHOD: &str = "session.recover";
    let params: RecoverSessionRequest = ok_or_respond!(
        serde_json::from_value(request.params.clone()),
        request.id,
        codes::INVALID_PARAMS,
        "session.recover: invalid params"
    );
    let parsed = ok_or_respond!(
        SessionRef::parse(&params.resume.session_ref),
        request.id,
        codes::INVALID_PARAMS,
        "session.recover"
    );
    let id = request.id;
    let refuse = |code: i32, kind: &str, message: String| {
        let mut response = err_response(id.clone(), code, format!("{METHOD}: {message}"));
        if let Response::Err { error, .. } = &mut response {
            error.data = Some(serde_json::json!({ "kind": kind }));
        }
        response
    };

    let Some(path) = sessions.session_log_path(&parsed.daemon, &parsed.session) else {
        return refuse(
            codes::INVALID_PARAMS,
            "not_found",
            not_found_message(&sessions, &parsed),
        );
    };
    let (log, torn_lines) = match load_for_recovery(&path) {
        Ok(loaded) => loaded,
        Err((kind, message)) => return refuse(codes::INVALID_PARAMS, kind, message),
    };

    let predecessor = match &params.predecessor_ref {
        None => None,
        Some(raw) => {
            let pref = match SessionRef::parse(raw) {
                Ok(pref) => pref,
                Err(e) => {
                    return refuse(
                        codes::INVALID_PARAMS,
                        "not_found",
                        format!("--predecessor: {e}"),
                    )
                }
            };
            let Some(ppath) = sessions.session_log_path(&pref.daemon, &pref.session) else {
                return refuse(
                    codes::INVALID_PARAMS,
                    "not_found",
                    format!("predecessor {}", not_found_message(&sessions, &pref)),
                );
            };
            match load_for_recovery(&ppath) {
                Ok((plog, _)) => Some((pref.to_canonical(), plog.snapshot())),
                Err((kind, message)) => {
                    return refuse(
                        codes::INVALID_PARAMS,
                        kind,
                        format!("predecessor: {message}"),
                    )
                }
            }
        }
    };
    let dangling = if params.close_calls {
        DanglingCalls::Close
    } else {
        DanglingCalls::Rerun
    };

    let plan = match plan_recovery(
        &log.snapshot(),
        predecessor.as_ref().map(|(_, events)| events.as_slice()),
        dangling,
    ) {
        Ok(plan) => plan,
        Err(e) => {
            let (kind, hint) = match &e {
                RecoveryError::PredecessorRequired { .. } => (
                    "predecessor_required",
                    " (pass it as `mu recover --predecessor <daemon>:<session>`)",
                ),
                RecoveryError::PredecessorNotNeeded => ("predecessor_not_needed", ""),
                RecoveryError::PredecessorMismatch { .. } => ("predecessor_mismatch", ""),
                RecoveryError::PredecessorUnusable { .. } => ("predecessor_unusable", ""),
                RecoveryError::Projection(_) => (
                    "unrecoverable",
                    "; the log has no boundary a head could fork at",
                ),
                RecoveryError::Unsound { .. } => {
                    return refuse(codes::INTERNAL_ERROR, "unsound_plan", format!("{e}"));
                }
            };
            return refuse(codes::INVALID_PARAMS, kind, format!("refused: {e}{hint}"));
        }
    };

    let mut resp = RecoverSessionResponse {
        applied: false,
        predecessor_session_id: parsed.session.clone(),
        branched_at_event_id: plan.continuation.fork_event_id,
        seeded_message_count: plan.continuation.messages.len(),
        damage: plan.damage.clone(),
        closed_calls: plan
            .closed_calls
            .iter()
            .map(|c| c.call_id.clone())
            .collect(),
        rebuilt_from: plan
            .rebuilt_from
            .as_ref()
            .and(predecessor.as_ref().map(|(r, _)| r.clone())),
        torn_lines,
        session_id: None,
        head_ref: None,
        fallback_unrunnable: Vec::new(),
    };
    if !params.apply {
        return ok_response(id, to_value_or_null(resp));
    }

    let born = birth_head(
        params.resume,
        &parsed,
        &log,
        plan.continuation,
        notif,
        sessions,
        factory,
        tools,
        skills,
        &daemon_info,
    );
    match born {
        Ok((session_id, fallback_unrunnable)) => {
            resp.applied = true;
            resp.head_ref = Some(format!("{}:{session_id}", daemon_info.daemon_id()));
            resp.session_id = Some(session_id);
            resp.fallback_unrunnable = fallback_unrunnable;
            ok_response(id, to_value_or_null(resp))
        }
        Err(e) => {
            let code = match e {
                BuildSessionError::BootstrapDurability(_) => codes::JOURNAL_UNAVAILABLE,
                BuildSessionError::Invalid(_) => codes::INVALID_PARAMS,
            };
            refuse(
                code,
                "head_not_born",
                format!("the new head was not born: {e}"),
            )
        }
    }
}

/// Why `<events_dir>/<daemon>/<session>.jsonl` could not be resolved.
fn not_found_message(sessions: &Sessions, r: &mu_core::protocol::SessionRef) -> String {
    let why = if !sessions.has_events_dir() {
        "this daemon keeps no logs on disk, and recover reads the file itself"
    } else {
        "no such log"
    };
    format!(
        "{}: {why} (looked for `{}/{}.jsonl` under the events dir)",
        r.to_canonical(),
        r.daemon,
        r.session
    )
}

/// Load a log for recovery, refusing one with unreadable lines before its
/// last readable event: events would be missing mid-history. Returns the
/// log and how many unreadable lines trail it. One read of the file gives
/// both, so a log still being appended to cannot slip a gap past the check.
fn load_for_recovery(
    path: &std::path::Path,
) -> Result<(SessionEventLog, usize), (&'static str, String)> {
    let (log, damage) = SessionEventLog::from_jsonl_checked(path)
        .map_err(|e| ("unreadable", format!("reading {}: {e}", path.display())))?;
    if !damage.gaps.is_empty() {
        return Err((
            "missing_lines",
            format!(
                "line(s) {:?} of {} are unreadable, so events are missing from the \
                 middle of the log; recover will not fork over a gap. Inspect those lines",
                damage.gaps,
                path.display()
            ),
        ));
    }
    Ok((log, damage.torn_lines))
}

/// The refusal for a head that could not be born: a bootstrap that could not
/// be made durable is the journal's fault (`JOURNAL_UNAVAILABLE`), anything
/// else the request's.
/// mu-051 P8b: a session's approval policy from the approver it declared
/// (spec §8). `none` refuses at once; `interactive` waits unless the
/// session or `[session] interactive_deny_after_secs` sets a limit; not
/// declared denies after `[session] approval_timeout_secs`.
fn resolve_approval(
    approver: Option<Approver>,
    deny_after_secs: Option<u64>,
    config: &mu_core::config::SessionConfig,
) -> Result<ApprovalPolicy, String> {
    match (approver, deny_after_secs) {
        (Some(Approver::Interactive), own) => Ok(ApprovalPolicy::Interactive {
            deny_after_secs: own.or(config.interactive_deny_after_secs),
        }),
        (_, Some(_)) => Err("deny_after_secs needs approver: interactive".to_string()),
        (Some(Approver::Nobody), None) => Ok(ApprovalPolicy::Refuse),
        (None, None) => Ok(ApprovalPolicy::Bounded {
            secs: config.approval_timeout_secs,
        }),
    }
}

fn birth_error(id: Value, method: &str, error: BuildSessionError) -> Response<Value> {
    match error {
        BuildSessionError::BootstrapDurability(error) => err_response(
            id,
            codes::JOURNAL_UNAVAILABLE,
            format!("{method}: persisting resume bootstrap: {error}"),
        ),
        BuildSessionError::Invalid(error) => {
            err_response(id, codes::INVALID_PARAMS, format!("{method}: {error}"))
        }
    }
}

/// Birth a live head continuing `predecessor_log` from `continuation`:
/// the capability rules, the durable seed events and the build that
/// `session.resume` and `session.recover` share. Returns the new session id
/// and the fallback ranks it cannot use.
#[allow(clippy::too_many_arguments)]
fn birth_head(
    params: mu_core::protocol::ResumeSessionRequest,
    parsed: &mu_core::protocol::SessionRef,
    predecessor_log: &SessionEventLog,
    continuation: mu_core::agent::Continuation,
    notif: NotificationWriter,
    sessions: Sessions,
    factory: ProviderFactory,
    tools: Arc<Vec<Arc<dyn Tool>>>,
    skills: Arc<Vec<mu_core::skill::loader::LoadedSkill>>,
    daemon_info: &DaemonInfo,
) -> Result<(String, Vec<String>), BuildSessionError> {
    // mu-051 P8b: the new head declares its own approver.
    let approval = resolve_approval(
        params.approver,
        params.deny_after_secs,
        &daemon_info.config().session,
    )
    .map_err(BuildSessionError::Invalid)?;

    // Capability baseline (mu-mh4 fail-closed; mu-nqn5 is the real fix).
    //
    // When the predecessor's live capability handle is still present
    // (warm same-daemon resume) we start from it — the resume can only
    // intersect it down with the requested attenuations.
    //
    // When it is GONE — the NORMAL cold/rehydrated case, because a dead
    // session has no in-memory capability and we do not yet persist it
    // (mu-nqn5) — we FAIL CLOSED to the most-restrictive reasonable
    // baseline (`Capability::read_only`): no tools, ReadOnly side-effects
    // ceiling, autonomy disallowed. Falling back to `root()` here was the
    // panel-flagged attenuation-only-narrows violation: resume of a
    // restricted session would have WIDENED privileges, since
    // attenuate(root, attn) ⊇ attenuate(restricted_predecessor, attn).
    // The operator's `attenuations` can only narrow further from this
    // floor, never widen past it; explicit re-grants are out of scope
    // until capability persistence (mu-nqn5) lands.
    // mu-io71s: a resume on a daemon that has NO live predecessor is a fresh
    // launch — the predecessor is dead (its log is on disk, its in-memory
    // capability is gone) and the resuming daemon is the one the operator
    // spawned to run the resumed session (mu-solo always spawns its own
    // daemon, so this is the NORMAL case there). Granting the launch
    // capability (root, with the launch tool grant applied below) is
    // correct: the operator's `mu serve --tools` launch is the authority
    // boundary, and the resumed session is a new live session on THIS
    // daemon. The old fail-closed-to-read_only floor made the resumed
    // session silently useless — every tool call refused — while the TUI
    // looked normal (panel finding, mu-io71s).
    //
    // A WARM same-daemon resume (predecessor's live capability still
    // present) still intersects from it — resume can only narrow there.
    //
    // A COLD same-daemon resume (predecessor's live capability handle is
    // GONE — e.g. the session was closed on this still-running daemon)
    // FAILS CLOSED to read_only: the mu-mh4 attenuation-only-narrows
    // invariant. A restricted session closed and re-resumed on the same
    // daemon must NOT be re-granted root (that would widen privileges).
    //
    // mu-io71s: a CROSS-daemon resume (predecessor dead on a different
    // daemon) ALSO fails closed to read_only BY DEFAULT. The launch
    // capability grant is OPT-IN via `grant_launch_capability` — the
    // widening is caller-supplied, not inferred from a daemon-id string
    // compare (which is `rand::random()` per process and reclassifies a
    // restricted session as cross-daemon after a restart). mu-solo
    // `--resume` passes `true` (it spawns its own daemon, so the resuming
    // daemon IS the launch authority).
    let base_cap = if parsed.daemon == daemon_info.daemon_id() {
        // Same-daemon resume: intersect from the predecessor's live
        // capability if present (warm); fail closed to read_only if gone
        // (cold — the mu-mh4 invariant).
        sessions
            .capability(&parsed.session)
            .and_then(|h| h.lock().ok().map(|c| c.clone()))
            .unwrap_or_else(Capability::read_only)
    } else if params.grant_launch_capability {
        // Cross-daemon resume with explicit opt-in: the caller (mu-solo)
        // asserts the resuming daemon is the launch authority. Grant the
        // launch capability (root_launch_tool_capability populates
        // allowed_tools from the daemon's concrete tool list below).
        Capability::root()
    } else {
        // Cross-daemon resume WITHOUT opt-in: fail closed to read_only.
        // The mu-mh4 invariant — a restricted predecessor's log must not
        // be re-granted root without an explicit re-grant.
        Capability::read_only()
    };
    let resumed_capability = match &params.attenuations {
        Some(attn) => base_cap.attenuate(attn),
        None => base_cap,
    };
    // mu-io71s: grant autonomy DIRECTLY on the launch capability (like
    // create_session does), NOT via attenuation (which intersects and can
    // never widen root's Disallowed autonomy). Gated on the SAME cross-daemon
    // condition as root_launch_tool_capability — a same-daemon resume must
    // not widen autonomy past the predecessor's (mu-mh4 narrows-only).
    let resumed_capability =
        if parsed.daemon != daemon_info.daemon_id() && params.grant_launch_capability {
            let mut cap = resumed_capability;
            if let Some(autonomy) = &params.autonomy {
                cap.autonomy = autonomy.clone();
            }
            cap
        } else {
            resumed_capability
        };

    // mu-mh4 (panel finding 3): the actor is CALLER-SUPPLIED and
    // UNVERIFIED — there is no connection-derived identity threaded into
    // this handler (the serve layer authenticates the connection with a
    // trust-on-spawn bearer token, not a per-actor identity). Record it
    // as a CLAIMED identity so every projection of the HeadAttached event
    // knows the attribution is unverified and a model calling
    // session.resume cannot be mistaken for the operator. mu-nqn5 (and a
    // future identity layer) can stamp a verified identity alongside.
    let claimed_actor = params
        .actor
        .clone()
        .unwrap_or_else(|| "operator".to_string());

    // mu-mh4 (panel finding 4): NO authz check on who may resume the
    // predecessor. This handler has no requester-identity primitive to
    // check against — the serve layer authenticates the *connection*
    // with a trust-on-spawn bearer token (every authenticated connection
    // is daemon-local and equally trusted), and `create_session` itself
    // applies no per-actor capability gate either, so there is nothing to
    // mirror at this layer. Resume is therefore guarded by daemon-local
    // trust only; a real "may this actor resume this session" check waits
    // on the identity layer (mu-nqn5 follow-up).

    // The attach itself is a HeadAttached event on the new (live)
    // session's log — session identity continuous across serving daemons
    // (mu-mh4 design). Passed as a SEED EVENT so it is appended before the
    // session is registered (no audit-continuity gap — panel finding 4).
    let head_attached = EventPayload::HeadAttached {
        daemon_id: daemon_info.daemon_id().to_string(),
        claimed_actor,
        predecessor_session_id: parsed.session.clone(),
        branched_at_event_id: continuation.fork_event_id,
    };

    let continuation_seeded = EventPayload::ContinuationSeeded {
        predecessor_session_id: parsed.session.clone(),
        branched_at_event_id: continuation.fork_event_id,
        messages: continuation.messages.clone(),
    };
    // mu-048: the predecessor's cost at the fork rides with the history,
    // ceiling or not — an unarmed hop must not lose the chain's figure
    // (or its unknown-spend state) for a later ceiling to restore from. A
    // predecessor that is itself a head born before the carry existed
    // prices only its own calls: its chain's figure is unknown, and
    // unknown is what is carried (a ceiling restored from it locks).
    let predecessor_cost = if predecessor_log.inherits_uncarried_cost() {
        mu_core::session_cost::CostProjection::UNKNOWN
    } else {
        predecessor_log.cost_projection_in(daemon_info.rate_cards())
    };
    let cost_carried = EventPayload::CostCarried {
        session: predecessor_cost.session,
    };
    // mu-049: the lanes that already ran out of tokens in the chain ride
    // into the new head's durable bootstrap, so a resume of THIS head still
    // knows them (the head's own log is what its successor reads)
    let predecessor_caps = predecessor_log.capped_routes();
    let mut seed_events = vec![continuation_seeded, head_attached, cost_carried];
    if !predecessor_caps.is_empty() {
        seed_events.push(EventPayload::CapsCarried {
            routes: predecessor_caps
                .iter()
                .map(|(k, m)| mu_core::event_log::RouteRef {
                    provider_kind: k.clone(),
                    model: m.clone(),
                })
                .collect(),
        });
    }

    let new_session_id = build_and_register_session(BuildSessionRequest {
        selector: &params.provider,
        system_prompt: None,
        cwd: params.cwd,
        // mu-051 P2: a resumed head keeps the client its chain started with.
        client: predecessor_log.origin().1,
        // The fork-at-tail lineage: the new live session is parented on
        // the dead one, branched at its last clean boundary.
        parent_session_id: Some(parsed.session.clone()),
        branched_at_parent_event_id: continuation.fork_event_id,
        capability: resumed_capability,
        // mu-io71s: a cross-daemon resume with explicit opt-in
        // (grant_launch_capability) is a fresh launch — apply the launch
        // tool grant so the resumed session gets the daemon's `--tools`
        // capability. A same-daemon resume or a cross-daemon resume without
        // opt-in keeps its predecessor's capability (no widening).
        root_launch_tool_capability: parsed.daemon != daemon_info.daemon_id()
            && params.grant_launch_capability,
        seed_messages: continuation.messages,
        seed_events,
        cache_ttl: CacheTtl::default(),
        max_turns: None, // resume sessions inherit the cap from the predecessor
        effort: None,    // mu-vcbm: resumed sessions use the provider default
        // mu-048: the `[spend]` default arms a resumed head; its meter
        // restores from the predecessor's log — never from zero
        spend_ceiling: None,
        spend_carried: Some(predecessor_cost),
        // mu-049: the same role as the predecessor unless the caller names
        // one, and the lanes that already capped there stay capped — a
        // resume never walks back onto an empty account
        role: params
            .role
            .clone()
            .or_else(|| predecessor_log.fallback_role()),
        // an inherited role that no longer resolves must not block recovery
        role_inherited: params.role.is_none(),
        capped_routes: predecessor_caps,
        approval,
        notif,
        sessions: sessions.clone(),
        factory,
        tools,
        skills,
        daemon_info,
    })?;

    // mu-049: a role armed short is said to the caller, as on create
    let fallback_unrunnable = sessions
        .event_log(&new_session_id)
        .map(|log| log.fallback_unrunnable())
        .unwrap_or_default();
    Ok((new_session_id, fallback_unrunnable))
}

struct PendingBootstrap {
    path: PathBuf,
    armed: bool,
}

impl Drop for PendingBootstrap {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[derive(Debug)]
enum BuildSessionError {
    Invalid(String),
    BootstrapDurability(std::io::Error),
}

impl std::fmt::Display for BuildSessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(message) => f.write_str(message),
            Self::BootstrapDurability(error) => {
                write!(f, "persisting resume bootstrap: {error}")
            }
        }
    }
}

/// Input bundle for [`build_and_register_session`]. Groups the
/// request shape (selector / system prompt / parent linkage /
/// capability) and the daemon's runtime dependencies (notification
/// writer / sessions registry / provider factory / tools / daemon
/// info) into one struct so the call site reads cleanly.
struct BuildSessionRequest<'a> {
    // request shape
    selector: &'a ProviderSelector,
    system_prompt: Option<String>,
    /// mu-phl v0 / mu-045: operator's cwd at session creation time.
    /// Used to scope the recall providers attached via
    /// [`DaemonInfo::recall_providers`]. None → daemon falls back to
    /// `std::env::current_dir()` (back-compat).
    cwd: Option<PathBuf>,
    /// mu-051 P2: the client that asked for the session, for its
    /// `SessionOrigin` record. None when it did not say.
    client: Option<String>,
    parent_session_id: Option<String>,
    branched_at_parent_event_id: Option<u64>,
    capability: Capability,
    /// Root-session launch grants come from the daemon's concrete tool list
    /// (`mu serve --tools`, plus imported MCP and per-session tools), not from
    /// an agent-supplied attenuation request. When true, populate
    /// `Capability.allowed_tools` from the final session tool vector after
    /// per-session control/discovery tools are injected. Delegates/resumes keep
    /// their already-attenuated predecessor capability and must not be widened.
    root_launch_tool_capability: bool,
    /// mu-mh4: pre-seeded conversation history for a resumed/forked
    /// session (continuation projection of the predecessor's log).
    /// Empty for fresh and (current) delegate sessions.
    seed_messages: Vec<AgentMessage>,
    /// mu-mh4 (panel finding 4): system events to append to the new
    /// session's log immediately after `SessionCreated` and BEFORE the
    /// session is registered in the Sessions map. Appending here (rather
    /// than after registration) closes the audit-continuity race: a
    /// reader that observes the session in the registry is guaranteed to
    /// also see these seed events, because they are already durable on
    /// the log before the session becomes observable. Used by
    /// `session.resume` to seed `HeadAttached`. Empty otherwise.
    seed_events: Vec<EventPayload>,
    /// mu-f1a0: prompt-cache TTL tier for this session's provider.
    cache_ttl: CacheTtl,
    /// mu-779s: cap on assistant-message turns. `None` → use the
    /// provider-aware default (20 for Anthropic, 35 for OpenAI, etc.).
    /// `Some(n)` → cap at `n` turns. `Some(0)` → disable entirely.
    /// Forwarded as `AgentConfig::max_turns` to the agent loop.
    max_turns: Option<u32>,
    /// mu-vcbm: launch-time reasoning-effort default. Forwarded as
    /// `AgentConfig::effort`. `None` → provider's own default.
    effort: Option<String>,
    /// mu-048: the request's spend ceiling; `None` → the daemon's
    /// `[spend]` default (off unless enabled). Resolved and checked
    /// meterable before anything is written: an unmeterable lane or a
    /// half-set `[spend]` refuses the session with the reason.
    spend_ceiling: Option<mu_core::spend::SpendCeiling>,
    /// mu-048: a resume's predecessor cost projection — the meter of a
    /// continuation restores from it (never from zero). The figure itself
    /// is carried on the new head's log by the resume handler's
    /// `CostCarried` seed event, ceiling or not, so a chain of resumes
    /// adds up even across an unarmed hop.
    spend_carried: Option<mu_core::session_cost::CostProjection>,
    /// mu-049: the role the session's model was chosen from; its ranks
    /// become the session's circular fallback. `None` → no fallback.
    role: Option<String>,
    /// mu-049: `role` came from a predecessor's log, not the caller. A role
    /// the caller NAMED that cannot be resolved refuses the session; an
    /// inherited one that no longer resolves (renamed, removed, no roster on
    /// this daemon) must not stand between an operator and recovery — the
    /// session resumes without the fallback and says why.
    role_inherited: bool,
    /// mu-049: routes known to have capped (a resume's predecessor's
    /// `ProviderUsageLimit` records); empty for a fresh session.
    capped_routes: Vec<(Arc<str>, Arc<str>)>,
    /// mu-051 P8b: what an unanswered approval prompt does, from the
    /// declared approver ([`resolve_approval`]).
    approval: ApprovalPolicy,
    // runtime deps (daemon-global)
    notif: NotificationWriter,
    sessions: Sessions,
    factory: ProviderFactory,
    tools: Arc<Vec<Arc<dyn Tool>>>,
    skills: Arc<Vec<mu_core::skill::loader::LoadedSkill>>,
    daemon_info: &'a DaemonInfo,
}

/// Per-session tool list: the daemon's base tools plus a `spawn_worker`
/// tool scoped to THIS session, so a worker's results route back to this
/// session's mailbox (waking it) rather than the dead "supervisor" ghost.
/// The spawn_worker tool is only added in production (events_dir set) —
/// tests have no pot infrastructure. (mu-slat)
///
/// mu-7e21: autonomy tools are injected IFF the session's capability
/// grants them — gated on capability, NOT events_dir (they need no pot
/// infrastructure, only the session's own input channel). The tool
/// list is therefore capability-honest: a session that can't enter
/// autonomous mode never sees `start_autonomous`; one whose grant has
/// `allow_schedule_wakeup: false` sees `start_autonomous` but not
/// `schedule_wakeup`.
fn session_spawn_tools(
    base: &[Arc<dyn Tool>],
    sessions: &Sessions,
    daemon_info: &DaemonInfo,
    session_id: &str,
    autonomy: &mu_core::capability::AutonomyCapability,
) -> Vec<Arc<dyn Tool>> {
    use mu_core::capability::AutonomyCapability;

    // mu-dialogue per-session identity: the dialogue MCP connection is
    // daemon-shared (one pipe for all sessions, handshake fires once at
    // startup), so a session's peer id can only be bound at the tool layer —
    // the same idiom as spawn_worker/watch below. dialogue_say.from is forced
    // to this session's id; dialogue_poll.to defaults to it (so polling your
    // own inbox needs no argument). Tools the daemon didn't import (dialogue
    // server absent/unreachable) simply aren't present and pass through.
    let dialogue_identity =
        mu_peer::PeerId::mu_session(daemon_info.daemon_id(), session_id).to_string();
    let mut tools: Vec<Arc<dyn Tool>> = base
        .iter()
        .map(|t| match t.spec().name.as_str() {
            "dialogue_say" => Arc::new(crate::tools::SessionDialogueTool::new(
                t.clone(),
                dialogue_identity.clone(),
                "from",
                crate::tools::DialogueBind::Force,
            )) as Arc<dyn Tool>,
            "dialogue_poll" => Arc::new(crate::tools::SessionDialogueTool::new(
                t.clone(),
                dialogue_identity.clone(),
                "to",
                crate::tools::DialogueBind::Default,
            )) as Arc<dyn Tool>,
            // at-uws: same idiom for the MESH dm tool. The envelope names the
            // sending daemon but had no way to name the sending SESSION, so a
            // reply landed on the daemon's supervisor rather than whoever
            // wrote — the message arrived and the conversation then died. The
            // BARE session id (not the `mu:daemon:session` dialogue identity),
            // because the receiver already knows the daemon from `from` and
            // reassembles the pair itself.
            "dm" => Arc::new(crate::tools::SessionDialogueTool::new(
                t.clone(),
                session_id.to_string(),
                "from_session",
                crate::tools::DialogueBind::Force,
            )) as Arc<dyn Tool>,
            _ => t.clone(),
        })
        .collect();
    if daemon_info.events_dir().is_some() {
        let parent_tool_grant = crate::serve::worker::normalize_worker_tool_grant(
            base.iter().map(|tool| tool.spec().name),
        );
        tools.push(Arc::new(
            crate::tools::SpawnWorkerTool::new(
                // mu-qc08: a WEAK handle — a strong clone here deadlocks
                // shutdown (the tool lives in this session's own tool list).
                sessions.downgrade(),
                daemon_info.clone(),
                Some(session_id.to_string()),
            )
            .with_parent_tool_grant(parent_tool_grant),
        ));
        // mu-07g0: the session-side mailbox READ affordance — every session
        // can list/read its own durable mailbox (the wake inlines small
        // bodies; this covers truncated bodies and history). Weak handle:
        // mu-qc08 shutdown rule.
        tools.push(crate::tools::mailbox::mailbox_tool(
            sessions.downgrade(),
            session_id,
        ));
        // mu-watch-tool-wakeup-o03p: the `watch` tool — spawn a command,
        // wake THIS session when it exits. Same WEAK-handle discipline as
        // spawn_worker (it lives in this session's own tool list), and
        // scoped to this session_id so the wakeup routes back here.
        //
        // mu-spk7: injected only when the launch grant includes `bash`.
        // watch IS command execution — a session launched without bash
        // could still run allowlisted commands through it (observed: a
        // bare `mu ask` session reading files via watch("cat ...")), so
        // watch rides bash's grant. Within a granted session, mu-qnag
        // still gates every watched command through the daemon's bash
        // policy: a strict session's watch("cargo test") is rejected by
        // the SAME allowlist bash uses; `--bash-yolo` runs anything.
        if base.iter().any(|t| t.spec().name == "bash") {
            tools.push(Arc::new(crate::tools::WatchTool::new(
                sessions.downgrade(),
                session_id.to_string(),
                daemon_info.bash_settings().resolve_mode(),
            )));
        }
    }
    if let AutonomyCapability::Allowed {
        allow_schedule_wakeup,
        ..
    } = autonomy
    {
        tools.push(Arc::new(crate::tools::StartAutonomousTool::new(
            sessions.downgrade(),
            session_id.to_string(),
        )));
        if *allow_schedule_wakeup {
            tools.push(Arc::new(crate::tools::ScheduleWakeupTool::new(
                sessions.downgrade(),
                session_id.to_string(),
            )));
        }
    }
    tools
}

fn session_tool_name_set(tools: &[Arc<dyn Tool>]) -> HashSet<String> {
    tools.iter().map(|tool| tool.spec().name).collect()
}

/// mu-09z5y: whether a session can run a command, so its exec context is
/// worth recording: the daemon offers bash (watch is injected exactly then,
/// and runs through bash's mode) AND the session's grant allows bash OR
/// watch. A tool_free session, or one granted neither, can't; one granted
/// only watch can.
fn session_may_run_commands(daemon_tools: &[Arc<dyn Tool>], capability: &Capability) -> bool {
    daemon_tools.iter().any(|t| t.spec().name == "bash")
        && capability
            .allowed_tools
            .as_ref()
            .is_none_or(|allowed| allowed.contains("bash") || allowed.contains("watch"))
}

fn enforce_empty_tool_grant(capability: &Arc<Mutex<Capability>>, tools: &mut Vec<Arc<dyn Tool>>) {
    // A poisoned capability must not advertise authority we cannot establish.
    let empty = match capability.lock() {
        Ok(cap) => cap.allowed_tools.as_ref().is_some_and(HashSet::is_empty),
        Err(_) => {
            tracing::warn!(
                "session capability lock poisoned; clearing all session tools to fail closed; restart the daemon before retrying the session"
            );
            true
        }
    };
    if empty {
        tools.clear();
    }
}

fn apply_root_launch_tool_capability(
    capability: &Arc<Mutex<Capability>>,
    session_tools: &[Arc<dyn Tool>],
) {
    let allowed_tools = session_tool_name_set(session_tools);
    match capability.lock() {
        Ok(mut cap) => {
            // mu-io71s: intersect with the existing allowed_tools (if present)
            // rather than overwriting. A cross-daemon resume may carry
            // operator-supplied attenuations that narrow the tool axis; the
            // launch tool grant should grant the daemon's tools INTERSECTED
            // with that narrowing, not discard it. For a fresh root launch
            // (allowed_tools = None), the intersection is the full grant.
            cap.allowed_tools = Some(match cap.allowed_tools.take() {
                Some(existing) => existing.intersection(&allowed_tools).cloned().collect(),
                None => allowed_tools,
            });
        }
        Err(_) => {
            tracing::warn!(
                "session capability lock poisoned while applying launch tool grant;                  leaving allowed_tools unchanged"
            );
        }
    }
}

/// Shared session-creation logic for both `create_session` (root) and
/// `session.delegate` (child). Returns the new session_id on success
/// or a human-readable error on provider-construction failure.
fn build_and_register_session(req: BuildSessionRequest<'_>) -> Result<String, BuildSessionError> {
    let BuildSessionRequest {
        selector,
        system_prompt,
        cwd,
        client,
        parent_session_id,
        branched_at_parent_event_id,
        capability,
        root_launch_tool_capability,
        seed_messages,
        seed_events,
        notif,
        sessions,
        factory,
        tools,
        skills,
        daemon_info,
        cache_ttl,
        max_turns,
        effort,
        spend_ceiling,
        spend_carried,
        role,
        role_inherited,
        capped_routes,
        approval,
    } = req;
    let provider = factory(selector, cache_ttl)
        .map_err(|e| BuildSessionError::Invalid(format!("could not build provider: {e}")))?;

    // mu-049: the role's ranks, resolved and built before anything is
    // written — a role that cannot be resolved refuses the session with
    // the reason rather than running without the fallback it asked for.
    // `armed_role`: the role the loop walks — None when an inherited role
    // could not be resolved, so a later cap reads as a plain cap rather than
    // "no model left in role X" for a role that was never armed (the resume
    // already said why; FallbackArmed still records the attempt)
    let mut armed_role = role.clone();
    let role_routes = match &role {
        Some(role) => match resolve_role_routes(role, daemon_info, &factory, cache_ttl) {
            Ok(rr) => Some(rr),
            Err(e) if role_inherited => {
                armed_role = None;
                Some(RoleRoutes {
                    routes: Vec::new(),
                    ranks: Vec::new(),
                    unrunnable: vec![format!("{e} — resumed without the role's fallback")],
                })
            }
            Err(e) => return Err(BuildSessionError::Invalid(e)),
        },
        None => None,
    };

    // mu-048: arm the spend ceiling — the request's, else the `[spend]`
    // default — before anything is written: a half-set section or a lane
    // with no rate card refuses the session with the reason, never a
    // silently unlimited (or silently unmetered) run. A resume restores
    // its meter from the predecessor's projection; a fresh session starts
    // at zero.
    let spend = {
        let (kind, model) = (selector.provider_name(), selector.model());
        let ceiling = match spend_ceiling {
            Some(c) => Some(c),
            None => daemon_info
                .config()
                .spend
                .ceiling()
                .map_err(|e| BuildSessionError::Invalid(format!("[spend]: {e}")))?,
        };
        match ceiling {
            None => None,
            Some(ceiling) => {
                mu_core::spend::SpendCeiling::card_for(daemon_info.rate_cards(), kind, model)
                    .map_err(|e| BuildSessionError::Invalid(e.to_string()))?;
                let meter = match &spend_carried {
                    Some(projection) => {
                        mu_core::spend::SpendMeter::from_projection(ceiling, projection)
                    }
                    None => mu_core::spend::SpendMeter::new(ceiling),
                };
                Some((meter, EventPayload::SpendArmed { ceiling }))
            }
        }
    };

    let session_id = Sessions::next_id();
    let event_log = Arc::new(SessionEventLog::new(session_id.clone()));
    // mu-051 P4: publish each line this log appends, from the first.
    daemon_info.tap_session_log(&event_log);

    // Attach a per-session JSONL writer at
    // <events_dir>/<daemon_id>/<session_id>.jsonl. Ordinary fresh/delegated
    // sessions retain best-effort attachment. Resume bootstrap (`seed_events`
    // non-empty) is recovery-critical: a configured writer that cannot attach
    // fails construction before the head can become observable.
    let mut bootstrap_paths: Option<(PendingBootstrap, PathBuf)> = None;
    if let Some(events_dir) = daemon_info.events_dir() {
        let final_path = events_dir
            .join(daemon_info.daemon_id())
            .join(format!("{}.jsonl", session_id));
        let path = if seed_events.is_empty() {
            final_path.clone()
        } else {
            let pending = final_path.with_extension("jsonl.pending");
            bootstrap_paths = Some((
                PendingBootstrap {
                    path: pending.clone(),
                    armed: false,
                },
                final_path,
            ));
            pending
        };
        let attach = if seed_events.is_empty() {
            event_log.attach_disk_writer(&path)
        } else {
            event_log.attach_disk_writer_durable(&path)
        };
        if let Err(error) = attach {
            if !seed_events.is_empty() {
                return Err(BuildSessionError::BootstrapDurability(std::io::Error::new(
                    error.kind(),
                    format!("attaching {}: {error}", path.display()),
                )));
            }
            tracing::warn!(
                session_id = %session_id,
                path = %path.display(),
                error = %error,
                "could not attach disk writer; continuing in-memory only",
            );
        } else if let Some((pending, _)) = bootstrap_paths.as_mut() {
            pending.armed = true;
        }
    }

    let (kind_str, model_str) = (selector.provider_name(), selector.model());
    let kind_arc: Arc<str> = Arc::from(kind_str);
    let model_arc: Arc<str> = Arc::from(model_str);
    // mu-779s: per-session max_turns. The resolution order is:
    // 1. Request-supplied value (params.max_turns) — overrides all
    //    Some(0) means "disable cap entirely"
    // 2. Config's default_max_turns (if Some(n)) — operator default
    // 3. Provider-aware default (20 Anthropic, 35 OpenAI, etc.)
    let max_turns = max_turns
        .or_else(|| daemon_info.config().session.default_max_turns)
        .or_else(|| Some(mu_core::agent::loop_::default_max_turns_for(kind_str)));
    // Resolve this session's context limits once, here, where both the
    // route catalog and the daemon config are reachable, then record
    // them on the log so the status projections (forwarder/mcp) read the
    // effective soft/hard limits straight off the event stream rather
    // than re-deriving them. See `mu_core::session_status` for the
    // soft-limit / hard-limit / fill vocabulary.
    let (context_soft_limit, context_hard_limit, max_output_tokens) =
        resolve_context_limits(daemon_info, kind_str, model_str);
    let session_created = EventPayload::SessionCreated {
        provider_kind: kind_str.to_owned(),
        model: model_str.to_owned(),
        parent_session_id: parent_session_id.clone(),
        branched_at_parent_event_id,
        // mu-rf9x: register the provider's token-accounting convention so log
        // readers can interpret every usage record without provider arithmetic.
        usage_semantics: Some(provider.capabilities().usage_semantics),
    };
    let config_resolved = context_soft_limit.map(|soft| EventPayload::SessionConfigResolved {
        context_soft_limit: soft,
        context_hard_limit,
        max_output_tokens,
    });
    let resume_bootstrap = !seed_events.is_empty();
    let append_bootstrap = |payload| -> Result<(), BuildSessionError> {
        if resume_bootstrap && event_log.has_disk_writer() {
            event_log
                .append_durable(EventActor::System, payload)
                .map_err(BuildSessionError::BootstrapDurability)?;
        } else {
            event_log.append(EventActor::System, payload);
        }
        Ok(())
    };
    append_bootstrap(session_created)?;
    // mu-051 P2: where the session came from, so a fleet listing can say
    // which is which.
    // A creator that sent no cwd gets the daemon's own, which is what the
    // session falls back to (see `cwd` above).
    append_bootstrap(EventPayload::SessionOrigin {
        cwd: cwd.clone().or_else(|| std::env::current_dir().ok()),
        client: client.clone(),
    })?;
    if let Some(payload) = config_resolved {
        append_bootstrap(payload)?;
    }
    if let Some((_, armed)) = &spend {
        append_bootstrap(armed.clone())?;
    }
    // mu-59hmw: the authority this session starts with, on the record.
    if !capability.grants.is_empty() {
        let mut grants: Vec<String> = capability.grants.iter().map(|g| g.name.clone()).collect();
        grants.sort();
        append_bootstrap(EventPayload::GrantsArmed { grants })?;
    }
    // mu-09z5y: how this session's bash and watch children run (mode,
    // allowlist, redacted environment), recorded wherever the session is
    // built, so a resume into a different daemon records the new context.
    if session_may_run_commands(&tools, &capability) {
        append_bootstrap(crate::tools::exec_context::snapshot(
            &daemon_info.bash_settings().resolve_mode(),
            daemon_info.config().tools.record_env.as_deref(),
            std::env::vars_os(),
        ))?;
    }
    if let (Some(role), Some(rr)) = (&role, &role_routes) {
        if !rr.unrunnable.is_empty() {
            tracing::warn!(
                session_id = %session_id,
                role = %role,
                unrunnable = ?rr.unrunnable,
                "role armed without some of its ranks",
            );
        }
        append_bootstrap(EventPayload::FallbackArmed {
            role: role.clone(),
            ranks: rr.ranks.clone(),
            unrunnable: rr.unrunnable.clone(),
        })?;
    }

    // Resume birth metadata, inherited context, and lineage are one load-bearing
    // bootstrap sequence. Disk-backed construction durably appends all of them
    // before registration; ephemeral in-memory sessions preserve ordering.
    for payload in seed_events {
        append_bootstrap(payload)?;
    }
    if let Some((mut pending, final_path)) = bootstrap_paths {
        // Refuse publication over an existing canonical log. Session ids are
        // process-local counters, so this is the final defense against restart
        // collisions destroying earlier data.
        if final_path.exists() {
            return Err(BuildSessionError::BootstrapDurability(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!("refusing to replace existing {}", final_path.display()),
            )));
        }
        std::fs::rename(&pending.path, &final_path)
            .map_err(BuildSessionError::BootstrapDurability)?;
        if let Some(parent) = final_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            if let Err(error) = std::fs::File::open(parent).and_then(|dir| dir.sync_all()) {
                // Publication was not proven durable. Move the coherent file
                // back out of the discovery namespace before refusing. If the
                // rollback itself fails, preserve that fact in the returned IO
                // error rather than claiming only the sync failed.
                if let Err(rollback) = std::fs::rename(&final_path, &pending.path) {
                    // The coherent final file is already visible. Leave it in
                    // place and report both failures; do not let the pending
                    // guard pretend it can hide or delete that final path.
                    pending.armed = false;
                    return Err(BuildSessionError::BootstrapDurability(
                        std::io::Error::new(
                            error.kind(),
                            format!(
                                "syncing published bootstrap failed: {error}; rollback to {} failed: {rollback}",
                                pending.path.display()
                            ),
                        ),
                    ));
                }
                let _ = std::fs::File::open(parent).and_then(|dir| dir.sync_all());
                return Err(BuildSessionError::BootstrapDurability(error));
            }
        }
        pending.armed = false;
    }

    let pending_approvals = Arc::new(Mutex::new(HashMap::new()));
    // mu-phl v0 / mu-0bxv: build the new session's project context by
    // iterating the daemon's recall providers (set up at daemon startup
    // via DaemonInfo::with_recall_providers) against the effective cwd
    // and the session's capability. Computed BEFORE capability is moved
    // into capability_handle so we can borrow it.
    let project_context = build_project_context(daemon_info, cwd.as_deref(), &capability);
    // mu-recall-provenance-audit-vnc9.1 (P0): record the recall
    // injection set as provenance refs — {source, content-hash,
    // tokens}, never the text. Appended before `sessions.insert`
    // below, so (same as the mu-mh4 seed-event guarantee) no reader
    // can observe the session without the provenance event already
    // durable on its log. Skipped when recall produced nothing.
    if let Some(ctx) = &project_context {
        event_log.append(
            EventActor::System,
            mu_core::context::recall::recall_provenance_payload(ctx),
        );
    }
    // mu-c9b2l: a model the catalog has no entry or rule for runs on mu-ai's
    // unknown-model output floor, which quietly caps every response and cuts
    // big tool calls mid-argument. Say it once, here, while the selector is
    // in hand. Appended to the log like the other creation-time rows rather
    // than pushed through `events_tx`: a `session.callout` notification
    // emitted during creation races the create response, and would reach the
    // client for a session it has not been told the id of yet.
    if let Some(payload) = catalog_gap_callout(mu_core::model_catalog::global(), selector) {
        event_log.append(EventActor::System, payload);
    }
    // mu-7e21: snapshot the autonomy grant before `capability` moves
    // into its handle — the tool list is built from it (injection is
    // capability-gated; see session_spawn_tools).
    let autonomy = capability.autonomy.clone();
    let capability_handle = Arc::new(Mutex::new(capability));
    let provider_status = Arc::new(Mutex::new(
        super::super::provider_status::ProviderStatusTracker::new(),
    ));
    let autonomy_active = Arc::new(AtomicBool::new(false));
    let mailbox = Arc::new(super::super::mailbox::MailboxState::new());
    let (events_tx, events_rx) = tokio::sync::mpsc::channel(64);
    let mut session_tools = session_spawn_tools(
        tools.as_slice(),
        &sessions,
        daemon_info,
        &session_id,
        &autonomy,
    );
    // mu-onq8: always-on in-loop capability discovery. Ranks the session's
    // sibling tools (attenuated by this session's capability) plus the
    // daemon-discovered skills against a free-text intent, so the agent can
    // find the right capability in-loop instead of shelling out to the
    // allowlist-blocked bash path.
    let discover_siblings = Arc::new(session_tools.clone());
    session_tools.push(Arc::new(crate::tools::DiscoverTool::new(
        discover_siblings,
        skills.clone(),
        capability_handle.clone(),
        // mu-kex4.6.3: semantic ranking is opt-in via [index].semantic_discover.
        daemon_info.config().index.semantic_discover,
    )));
    // mu-explicit-empty-tools-y2tgo: enforce the empty grant AFTER every
    // infrastructure addition. The same capability gates execution, including
    // unsolicited tool calls; durable logging and mesh transport stay enabled.
    enforce_empty_tool_grant(&capability_handle, &mut session_tools);
    if root_launch_tool_capability {
        // mu-session-capability-allowed-tools-launch-grant-4hd8: a root
        // session's capability now reflects the actual launch-time tool
        // grant after daemon/imported/per-session tools are known. The set is
        // exact for invocation authority; posture still narrows separately via
        // max_side_effects / structured effects.
        apply_root_launch_tool_capability(&capability_handle, &session_tools);
    }
    let compaction_cfg = &daemon_info.config().compaction;
    let compaction_policy_override = resolve_compaction_policy(compaction_cfg);
    // mu-k011: discovery-bootstrap default. When session-start recall is
    // disabled (MU_NO_RECALL / `[recall].enabled = false`), an uninstructed
    // model declines instead of discovering; inject a short bootstrap so it
    // searches memory + calls the native `discover` tool (mu-onq8) on demand.
    // Conservative: applies only when the operator supplied no system prompt
    // of their own — see compose_system_prompt for the design rationale.
    let recall_enabled = daemon_info.config().recall_enabled();
    // mu-mu-bare-flag-fxc8: bare sessions suppress the bootstrap too —
    // hermetic means mu injects nothing the operator didn't supply.
    let bare = daemon_info.config().recall.bare;
    let effective_system_prompt = super::super::discovery_bootstrap::compose_system_prompt(
        system_prompt,
        recall_enabled,
        bare,
    );
    // mu-uz0n: implicit capability discovery — per-turn hint injection,
    // ranked by the same engine as the `discover` tool. Bare sessions
    // stay hermetic (no injection mu didn't get told to make), so they
    // get `None` and can't opt in at runtime either.
    //
    // mu-0x5i: a NON-bare session is always WIRED (skills aboard) even
    // when the feature is off, and the on/off decision lives in the
    // shared `LiveHintConfig` seeded from `[index].discover_injection`.
    // That split is what makes `/config index.discover_injection=true`
    // work mid-session — flipping a bool can't conjure the skill list.
    // The live `enabled` gates BOTH halves: the per-turn hints here and
    // the unknown-tool suggestion in `execute_tools`.
    let index_cfg = &daemon_info.config().index;
    let live_hints = (!bare).then(|| {
        Arc::new(mu_core::context::capability_hints::LiveHintConfig::new(
            index_cfg.discover_injection,
            index_cfg.discover_injection_limit,
            index_cfg.discover_injection_min_score_ratio,
            index_cfg.discover_injection_semantic,
        ))
    });
    let discover_hints =
        live_hints
            .clone()
            .map(|live| mu_core::context::capability_hints::DiscoverHints {
                skills: skills.clone(),
                live,
            });
    let recall_cfg = &daemon_info.config().recall;
    let kx_hints = (recall_cfg.kx && !bare).then(|| {
        let hints = match &recall_cfg.kx_binary {
            Some(path) => mu_core::context::kx_hints::KxHints::new(path.clone()),
            None => mu_core::context::kx_hints::KxHints::default_binary(),
        };
        hints
            .with_limit(recall_cfg.kx_limit)
            .with_min_score(recall_cfg.kx_min_score)
    });
    // mu-pcvqx: prompt-relevant memory injection. Gated like session-start
    // memory recall (`recall_enabled()` covers `[recall].enabled` and
    // `MU_NO_RECALL`) AND like kx (bare sessions are hermetic) — this is
    // memory injection, so the operator's "no injection" levers must
    // silence it. Shares `[recall].memory_binary` with the session-start
    // provider: one CLI, one path to configure.
    let memory_hints = (recall_cfg.memory_hints && recall_enabled && !bare).then(|| {
        let hints = match &recall_cfg.memory_binary {
            Some(path) => mu_core::context::memory_hints::MemoryHints::new(path.clone()),
            None => mu_core::context::memory_hints::MemoryHints::default_binary(),
        };
        hints
            .with_limit(recall_cfg.memory_hints_limit)
            .with_min_score(recall_cfg.memory_hints_min_score)
            .with_timeout(std::time::Duration::from_millis(
                recall_cfg.memory_hints_timeout_ms,
            ))
    });
    // mu-context-limits-wire phase 2: shared live soft limit. Seeded with
    // the resolved soft limit (0 = unknown ⇒ loop uses its config/default
    // fallback). session.set_config writes this atomic and the loop reads
    // it at each compaction check — no restart needed.
    let live_context_soft_limit = Arc::new(AtomicU64::new(context_soft_limit.unwrap_or(0)));
    let agent = AgentLoop::spawn(SpawnArgs {
        provider,
        provider_kind: kind_arc,
        model: model_arc,
        tools: session_tools,
        live_context_soft_limit: live_context_soft_limit.clone(),
        config: AgentConfig {
            system_prompt: effective_system_prompt.map(SpanText::from),
            max_turns,
            project_context,
            // The compaction trigger IS the soft limit (resolved above and
            // recorded as SessionConfigResolved), so the point mu compacts
            // and the denominator the status meter shows are one number.
            // None (unknown route) ⇒ the loop falls back to its own
            // default; the daemon never injects a magic constant here.
            compaction_threshold: context_soft_limit.map(|s| s as usize),
            // mu-ub6q: reserve the model's output budget below the soft
            // limit so compaction fires with room for the response, not
            // only once the input alone reaches the window. None route ⇒
            // 0 ⇒ no reservation (unchanged behavior).
            max_output_tokens: max_output_tokens.unwrap_or(0) as usize,
            context_hard_limit: context_hard_limit.map(|h| h as usize),
            compaction_policy_override,
            // mu-mh4: seed the loop with the continuation history when
            // this session is a resume/fork-at-tail; empty otherwise.
            seed_messages,
            discover_hints,
            kx_hints,
            memory_hints,
            // mu-vcbm: launch-time effort default → loop's standing effort.
            effort: effort.map(|e| Arc::from(e.as_str())),
            // mu-ucjhg: guard-refusal floor; config-driven only.
            max_guard_refusals: daemon_info.config().session.max_guard_refusals,
            // mu-048: a resume is a continuation of its predecessor's log —
            // the same signal that gates the durable bootstrap above.
            continuation: resume_bootstrap,
            // mu-048: the ceiling resolved above (request or `[spend]`),
            // fresh or restored from the predecessor; the process-global
            // catalog prices it
            spend_meter: spend.map(|(meter, _)| meter),
            rate_cards: daemon_info.rate_cards_override(),
            // mu-049: the role's ranks (resolved above via `agent-role`,
            // the ONE roster), walked circularly on a usage cap
            fallback_routes: role_routes
                .as_ref()
                .map(|rr| rr.routes.clone())
                .unwrap_or_default(),
            fallback_role: armed_role.as_deref().map(Arc::from),
            fallback_unrunnable: role_routes
                .as_ref()
                .map(|rr| {
                    rr.unrunnable
                        .iter()
                        .map(|u| Arc::from(u.as_str()))
                        .collect()
                })
                .unwrap_or_default(),
            capped_routes,
            // mu-frvot: the cap's last turn is an answer turn unless the
            // operator turned it off.
            final_answer_turn: daemon_info.config().session.final_answer_turn,
            approval,
        },
        events: events_tx,
        pending_approvals: pending_approvals.clone(),
        capability: capability_handle.clone(),
    });
    let input_tx = agent.sender();
    let agent_handle = tokio::spawn(async move {
        let _ = agent.join().await;
    });
    let (status_tx, status_rx) = tokio::sync::watch::channel(None);
    let forwarder_handle = tokio::spawn(forward_events(
        session_id.clone(),
        events_rx,
        notif.clone(),
        event_log.clone(),
        ForwarderLiveState {
            provider_status: provider_status.clone(),
            autonomy_active: autonomy_active.clone(),
            approvals_changed: sessions.approvals_changed(),
        },
        daemon_info.daemon_id().to_string(),
        Some(status_tx),
    ));

    sessions.insert(
        session_id.clone(),
        crate::serve::sessions::NewSession {
            input_tx,
            forwarder: forwarder_handle,
            agent: agent_handle,
            event_log,
            pending_approvals,
            parent_session_id,
            capability: capability_handle,
            cache_ttl,
            provider_status,
            mailbox,
            status_watch: Some(status_rx),
            autonomy_active,
            live_context_soft_limit,
            live_discover_hints: live_hints,
        },
    );

    // mu-6s7s: give the session its own mesh presence and inbox, so peers
    // address whoever is conversing rather than the host daemon. After the
    // registry insert, so an immediate DM finds a deliverable session.
    // Detached: this path is sync and the mesh must not fail session creation.
    // No matching leave — mu has no session teardown (see MeshSessions).
    if let Some(mesh) = daemon_info.mesh_sessions() {
        mesh.join_detached(&session_id);
    }

    Ok(session_id)
}

/// mu-phl v0 (mu-0bxv): iterate the daemon's recall providers against
/// the effective cwd + session capability, collecting all returned
/// items into a single [`ProjectContext`].
///
/// Returns `None` when no items were produced (either no providers
/// configured — the test default — or all providers returned empty).
/// `None` is the back-compat case: downstream
/// [`assemble_rope_with_context`] takes `Option<&ProjectContext>` and
/// no-ops on `None`, producing the pre-mu-phl rope layout.
///
/// `cwd` resolution: caller's `cwd` parameter is honored when `Some`;
/// `None` falls back to `std::env::current_dir()`. If both fail
/// (extremely unlikely), uses `/` as a defensible last resort — the
/// recall providers will produce empty results, which is correct.
fn build_project_context(
    daemon_info: &DaemonInfo,
    cwd: Option<&std::path::Path>,
    capability: &Capability,
) -> Option<ProjectContext> {
    let providers = daemon_info.recall_providers();
    if providers.is_empty() {
        return None;
    }

    let resolved_cwd: PathBuf = cwd
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")));

    let mut items: Vec<RecalledItem> = Vec::new();
    for provider in providers {
        items.extend(provider.recall(&resolved_cwd, capability));
    }

    if items.is_empty() {
        None
    } else {
        Some(ProjectContext { items })
    }
}

/// Pull a (kind, model) pair out of a `ProviderSelector` for logging
/// purposes. The protocol-level enum is already snake_case on the
/// wire; we just want a flat (string, string) for the event payload.
/// mu-049: a role's ranks as armed for an in-session fallback.
struct RoleRoutes {
    /// Every rank that could be built, in rank order.
    routes: Vec<mu_core::agent::FallbackRoute>,
    /// The same ranks as `provider_kind/model`, for the durable record.
    ranks: Vec<String>,
    /// Ranks that cannot run in a mu session, each with why.
    unrunnable: Vec<String>,
}

/// mu-049: one `[[<role>.ranked]]` entry of `agent_roles.toml`. Only what
/// the fallback needs; the seat keys (`tools`, `focus`, `seam`, …) are the
/// dispatchers' and are ignored here.
#[derive(serde::Deserialize)]
struct RosterRank {
    provider: String,
    model: String,
    /// Per-rank server (`agent-role --env`): a rank that dials its own
    /// endpoint or holds its own lease is the dispatcher's to arrange.
    #[serde(default)]
    endpoint: Option<String>,
    #[serde(default)]
    lease: Option<String>,
}

#[derive(serde::Deserialize)]
struct RosterRole {
    #[serde(default)]
    ranked: Vec<RosterRank>,
}

/// mu-049: where the roster is — the file `agent-role` reads, found exactly
/// the way it finds it (`$AGENT_ROLES`, else `~/.config/mu/agent_roles.toml`)
/// and nothing else, so the model a dispatcher picked and the ranks the
/// session falls back through always come from the same file.
fn agent_roles_path() -> Result<PathBuf, String> {
    if let Some(p) = std::env::var_os("AGENT_ROLES").filter(|p| !p.is_empty()) {
        return Ok(PathBuf::from(p));
    }
    std::env::var_os("HOME")
        .map(|h| PathBuf::from(h).join(".config/mu/agent_roles.toml"))
        .ok_or_else(|| "no roster: neither AGENT_ROLES nor HOME is set".into())
}

/// mu-049: resolve `role` to its ranked models from `agent_roles.toml` — the
/// one roster — and build each rank the way `set_route` builds a route. The
/// file is read directly rather than through `agent-role`: what that script
/// adds over the file (an `AGENT_ROLE_PIN`, lease-aware ollama order) never
/// reaches a session's fallback, because a pinned model is an explicit one
/// (dispatched with no role) and local ranks are not switch targets. A rank
/// mu cannot run in place is listed as unrunnable with the reason, never
/// dropped silently. An unreadable roster, an unknown role, or a role with no
/// ranks is an error.
fn resolve_role_routes(
    role: &str,
    daemon_info: &DaemonInfo,
    factory: &ProviderFactory,
    cache_ttl: CacheTtl,
) -> Result<RoleRoutes, String> {
    let path = agent_roles_path()?;
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("role {role}: reading {}: {e}", path.display()))?;
    let ranks = parse_role_ranks(&text, role)
        .map_err(|e| format!("role {role}: {} {e}", path.display()))?;
    let mut rr = RoleRoutes {
        routes: Vec::new(),
        ranks: Vec::new(),
        unrunnable: Vec::new(),
    };
    for rank in ranks {
        let label = format!("{}/{}", rank.provider, rank.model);
        // a rank that dials its own endpoint or holds its own lease runs
        // under arrangements the dispatcher makes per call
        if rank.endpoint.is_some() || rank.lease.is_some() {
            rr.unrunnable.push(format!(
                "{label} (local: needs the dispatcher's lease/endpoint)"
            ));
            continue;
        }
        let (p, m) =
            crate::serve::factory::resolve_launch_selection(&rank.provider, Some(&rank.model));
        let selector = match crate::serve::factory::selector_from_cli(&p, m.as_deref()) {
            Ok(s) => s,
            // a rank mu's own client does not speak. claude-oauth is the
            // common one: it runs as `claude -p` (a fork-exec of the claude
            // CLI) from the dispatcher, a separate agent a mu session cannot
            // hand its conversation to mid-turn
            Err(_) if rank.provider == "claude-oauth" => {
                rr.unrunnable.push(format!(
                    "{label} (runs as `claude -p` from the dispatcher, not inside a mu session)"
                ));
                continue;
            }
            Err(_) => {
                rr.unrunnable
                    .push(format!("{label} (not a provider mu speaks)"));
                continue;
            }
        };
        // a local rank (the shared ollama box, a vLLM or config-defined
        // endpoint) runs under the dispatcher's arrangements — its lease, a
        // server slot — which a session switching in place cannot take
        if rank_needs_the_dispatcher(&selector) {
            rr.unrunnable.push(format!(
                "{label} (local: needs the dispatcher's lease/endpoint)"
            ));
            continue;
        }
        // Deliberately NO route-catalog check here, unlike `set_route`: the
        // catalog's compiled lists (route_catalog.rs) do not carry the
        // roster's hosted models — gpt-6-astra, z-ai/glm-5.2, kimi — so the
        // check would disarm nearly every real rank. The factory builds a
        // client, it does not check the model exists: a mistyped roster model
        // is armed here and fails on its first request after a switch —
        // exactly as it fails dispatched with `mu ask`, which uses the same
        // factory and no catalog check either.
        //
        // Built once now so a rank that cannot be built is named at creation;
        // that instance is dropped, and the route's builder builds it again
        // at the switch, from the credentials current THEN (a Codex token the
        // active provider rotated in the meantime).
        if let Err(e) = factory(&selector, cache_ttl) {
            rr.unrunnable
                .push(format!("{label} (could not build: {e})"));
            continue;
        }
        let build: mu_core::agent::RouteBuilder = {
            let factory = factory.clone();
            let selector = selector.clone();
            Arc::new(move || factory(&selector, cache_ttl).map_err(|e| e.to_string()))
        };
        let (kind, model) = (selector.provider_name(), selector.model());
        let (soft, hard, max_out) = resolve_context_limits(daemon_info, kind, model);
        rr.ranks.push(format!("{kind}/{model}"));
        rr.routes.push(mu_core::agent::FallbackRoute {
            build,
            provider_kind: Arc::from(kind),
            model: Arc::from(model),
            max_output_tokens: max_out.unwrap_or(0) as usize,
            context_soft_limit: soft.unwrap_or(0),
            context_hard_limit: hard.unwrap_or(0),
        });
    }
    Ok(rr)
}

/// mu-049: `role`'s ranks from the roster text, in rank order.
fn parse_role_ranks(text: &str, role: &str) -> Result<Vec<RosterRank>, String> {
    let roster: std::collections::BTreeMap<String, toml::Value> =
        toml::from_str(text).map_err(|e| format!("is not a readable roster: {e}"))?;
    let entry = roster
        .get(role)
        .ok_or_else(|| "has no such role".to_owned())?
        .clone();
    let parsed: RosterRole = entry
        .try_into()
        .map_err(|e| format!("has a malformed role: {e}"))?;
    if parsed.ranked.is_empty() {
        return Err("lists no ranks for it".into());
    }
    Ok(parsed.ranked)
}

/// mu-049: a rank whose server the dispatcher arranges per call (the
/// shared-box lease, a per-rank endpoint, a slot), so a session cannot
/// switch onto it in place.
fn rank_needs_the_dispatcher(selector: &ProviderSelector) -> bool {
    matches!(
        selector,
        ProviderSelector::Ollama { .. }
            | ProviderSelector::Vllm { .. }
            | ProviderSelector::Configured { .. }
    )
}

/// mu-c9b2l: the startup alarm for a model the catalog has never heard of.
///
/// `[models.*]` / `[model_rules.*]` carry each model's `max_output_tokens`.
/// A model with neither gets mu-ai's conservative unknown-model floor, and on
/// a wire that sends the field regardless that floor IS the response ceiling
/// — a few thousand tokens, whatever the model can really produce. Nothing
/// else reports it: the session runs, replies come back short, and large tool
/// calls are cut mid-argument until somebody reads the wire. So say it once,
/// at creation, with the entry that fixes it — as a durable log row for
/// readers and status projections, and a `tracing::warn!` for the operator
/// watching the daemon.
///
/// `None` when the catalog states a cap, or when the wire omits the field
/// (OpenAI Responses) and the server's own model maximum stands instead.
/// Takes the catalog explicitly so the decision is testable without reading
/// the operator's `models.toml` (bead mu-nzxa).
fn catalog_gap_callout(
    catalog: &mu_core::model_catalog::ModelCatalogConfig,
    selector: &ProviderSelector,
) -> Option<EventPayload> {
    use mu_ai::providers::output_limits::{
        explicit_max_tokens_for_model_with_catalog, max_tokens_for_model_with_catalog,
    };

    if !wire_sends_the_output_floor(selector) {
        return None;
    }
    let (provider, model) = (selector.provider_name(), selector.model());
    if explicit_max_tokens_for_model_with_catalog(catalog, model).is_some() {
        return None;
    }
    let floor = max_tokens_for_model_with_catalog(catalog, model);
    tracing::warn!(
        provider = %provider,
        model = %model,
        max_tokens = floor,
        "model absent from the catalog; every request sends the unknown-model output floor"
    );
    Some(EventPayload::Callout {
        category: "warning".to_owned(),
        title: "model not in the catalog".to_owned(),
        body: serde_json::json!({
            "provider": provider,
            "model": model,
            "max_tokens": floor,
            "fix": format!(
                "add a [models.\"{model}\"] entry with max_output_tokens = <this model's \
                 real output ceiling> to ~/.config/mu/models.toml"
            ),
        }),
        theme: Some("warning".to_owned()),
        context_refs: vec!["bead:mu-c9b2l".to_owned()],
    })
}

/// mu-c9b2l: does this wire send a `max_tokens` it has to invent when the
/// catalog is silent? Anthropic Messages REQUIRES the field and openai-chat
/// takes it unconditionally, so both fall back to the floor — and ollama
/// (Messages) and vllm (openai-chat) inherit that from the providers they
/// wrap. The OpenAI Responses wire makes it optional and OMITS it instead,
/// leaving the server's own model maximum in force, so there is nothing to
/// warn about (mu-provider-drift-2026q3-y43la).
fn wire_sends_the_output_floor(selector: &ProviderSelector) -> bool {
    match selector {
        ProviderSelector::AnthropicApi { .. }
        | ProviderSelector::AnthropicOauth { .. }
        | ProviderSelector::Ollama { .. }
        | ProviderSelector::Openrouter { .. }
        | ProviderSelector::Vllm { .. } => true,
        ProviderSelector::OpenaiApi { .. } | ProviderSelector::OpenaiCodex { .. } => false,
        ProviderSelector::Configured { protocol, .. } => {
            matches!(protocol.as_str(), "openai-chat" | "anthropic-messages")
        }
    }
}

/// `ticket` (spec mu-046 WP4): when the ingest pipeline journaled this
/// ask's `CommandReceived` into the session's own event log, the
/// ticket rides into `AgentInput::UserMessage` here so the agent loop
/// can carry it back out on the turn's terminal `Done` — the forwarder
/// then writes the `CommandSucceeded`/`CommandFailed` receipt with the
/// correct pairing. If the send below FAILS, the ticket dies with the
/// input; the pipeline (which kept its own echo) writes the failure
/// receipt at handler completion instead — delivery failure is an
/// outcome.
pub async fn handle_ask_session(
    request: Request<Value>,
    sessions: Sessions,
    ticket: Option<mu_core::command_journal::CommandTicket>,
) -> Response<Value> {
    let params: AskSessionRequest = ok_or_respond!(
        serde_json::from_value(request.params.clone()),
        request.id,
        codes::INVALID_PARAMS,
        "ask_session: invalid params"
    );

    // mu-autonomous-sleep-operability-f4ib.3: autonomous mode is a
    // distinct non-interactive state. Letting a journaled `ask_session`
    // enter the loop during autonomy makes its CommandTicket wait for
    // the autonomous run's terminal Done; long-running/sleeping runs
    // then leave healthy CommandReceived orphans. Reject busy here so
    // the pipeline writes an immediate CommandRejected receipt.
    if sessions.autonomy_active(&params.session_id) {
        if let Some(sleep) = sessions.autonomous_sleep_status(&params.session_id) {
            return err_response(
                request.id,
                codes::INVALID_PARAMS,
                format!(
                    "ask_session: session {} is parked until unix_ms {} ({:?}); message was not queued. Wait for wakeup, cancel the autonomous run, or use an explicit wake/cancel control surface.",
                    params.session_id, sleep.wake_at_unix_ms, sleep.reason
                ),
            );
        }
        return err_response(
            request.id,
            codes::INVALID_PARAMS,
            format!(
                "ask_session: session {} is running autonomously; wait for \
                 session.autonomous_terminated or cancel the outstanding run before asking again",
                params.session_id
            ),
        );
    }

    // Brief sync lock to clone the sender; lock dropped before the
    // await below.
    let sender = sessions.input_sender(&params.session_id);

    match sender {
        None => err_response(
            request.id,
            codes::INVALID_PARAMS,
            format!("session not found: {}", params.session_id),
        ),
        Some(tx) => {
            let msg = AgentMessage::User {
                content: params.user_message,
            };
            // mu-vcbm: a per-turn `/effort` selection rides in with the
            // ask and updates the session's standing effort stickily.
            let effort = params.effort.map(|e| Arc::from(e.as_str()));
            // Boxed to keep AgentInput's variant size small (clippy
            // large_enum_variant) — tickets ride rarely-hot paths.
            let command_event_id = ticket.as_ref().map(|t| t.command_event_id);
            match tx
                .send(AgentInput::UserMessage(msg, ticket.map(Box::new), effort))
                .await
            {
                Ok(_) => {
                    let resp = AskSessionResponse {
                        accepted: true,
                        command_event_id,
                    };
                    ok_response(request.id, to_value_or_null(resp))
                }
                Err(_) => err_response(
                    request.id,
                    codes::INTERNAL_ERROR,
                    "session loop has terminated",
                ),
            }
        }
    }
}

pub async fn handle_cancel_session(request: Request<Value>, sessions: Sessions) -> Response<Value> {
    let params: CancelSessionRequest = ok_or_respond!(
        serde_json::from_value(request.params.clone()),
        request.id,
        codes::INVALID_PARAMS,
        "cancel_session: invalid params"
    );

    let sender = sessions.input_sender(&params.session_id);
    match sender {
        None => err_response(
            request.id,
            codes::INVALID_PARAMS,
            format!("session not found: {}", params.session_id),
        ),
        Some(tx) => {
            // best-effort cancel — if the loop already terminated,
            // the send fails silently, but we still report cancelled.
            let _ = tx.send(AgentInput::Cancel).await;
            let resp = CancelSessionResponse { cancelled: true };
            ok_response(request.id, to_value_or_null(resp))
        }
    }
}

pub async fn handle_cancel_outstanding(
    request: Request<Value>,
    sessions: Sessions,
) -> Response<Value> {
    // mu-035 Phase C: narrow-cancel of the current provider call.
    // Sends AgentInput::CancelOutstanding through the session's input
    // channel; the agent loop aborts the in-flight stream / tool and
    // emits Done(Aborted), then continues to wait for the next ask.
    // Session stays alive.
    let params: CancelOutstandingRequest = ok_or_respond!(
        serde_json::from_value(request.params.clone()),
        request.id,
        codes::INVALID_PARAMS,
        "cancel_outstanding: invalid params"
    );

    let sender = sessions.input_sender(&params.session_id);
    match sender {
        None => err_response(
            request.id,
            codes::INVALID_PARAMS,
            format!("session not found: {}", params.session_id),
        ),
        Some(tx) => {
            // mu-035 Phase D: snapshot the live tracker BEFORE
            // dispatching the cancel. The tracker is updated
            // write-through by the forwarder on every ProviderStatus
            // event, so this is the best approximation of "state at
            // the moment of the cancel" we can compute server-side.
            // None means no call was outstanding — was_in = Idle and
            // canceled = false even if the send succeeds (the loop
            // is between asks and will drop the input on receipt).
            let snapshot = sessions.provider_status_snapshot(&params.session_id);
            let was_in = snapshot
                .as_ref()
                .map(|s| s.kind)
                .unwrap_or(mu_core::protocol::ProviderStatusKind::Idle);
            let had_outstanding = snapshot.is_some();

            let reason = params.reason.unwrap_or_else(|| "client request".into());
            // best-effort — if the loop already terminated, send fails
            // silently and we report canceled=false.
            let send_ok = tx
                .send(AgentInput::CancelOutstanding {
                    reason: reason.clone(),
                })
                .await
                .is_ok();
            let resp = CancelOutstandingResponse {
                canceled: send_ok && had_outstanding,
                was_in,
            };
            ok_response(request.id, to_value_or_null(resp))
        }
    }
}

/// mu-lzkv6: session.clear_context — deliver AgentInput::ClearContext to
/// the session's loop. The loop drops history + tool memory and emits
/// the durable ContextCleared marker; session stays alive and continuous.
pub async fn handle_clear_context(request: Request<Value>, sessions: Sessions) -> Response<Value> {
    let params: mu_core::protocol::ClearContextRequest = ok_or_respond!(
        serde_json::from_value(request.params.clone()),
        request.id,
        codes::INVALID_PARAMS,
        "clear_context: invalid params"
    );
    match sessions.input_sender(&params.session_id) {
        None => err_response(
            request.id,
            codes::INVALID_PARAMS,
            format!("session not found: {}", params.session_id),
        ),
        Some(tx) => {
            let reason = params
                .reason
                .unwrap_or_else(|| "client request".to_string());
            let cleared = tx
                .send(mu_core::agent::AgentInput::ClearContext { reason })
                .await
                .is_ok();
            let resp = mu_core::protocol::ClearContextResponse { cleared };
            ok_response(request.id, to_value_or_null(resp))
        }
    }
}

pub fn handle_session_stats(request: Request<Value>, sessions: Sessions) -> Response<Value> {
    let params: SessionStatsRequest = ok_or_respond!(
        serde_json::from_value(request.params.clone()),
        request.id,
        codes::INVALID_PARAMS,
        "session.stats: invalid params"
    );

    let log = some_or_respond!(
        sessions.event_log(&params.session_id),
        request.id,
        codes::INVALID_PARAMS,
        format!("session not found: {}", params.session_id)
    );

    let (provider_kind, model) = match log.provider_info() {
        Some((k, m)) => (Some(k), Some(m)),
        None => (None, None),
    };

    let live_guards = sessions
        .guard_labels(&params.session_id)
        .map(|labels| labels.into_iter().map(String::from).collect());
    let resp = SessionStatsResponse {
        session_id: params.session_id,
        provider_kind,
        model,
        started_at_unix_ms: log.started_at_unix_ms(),
        last_activity_unix_ms: log.last_activity_unix_ms(),
        event_count: log.len() as u32,
        ask_count: log.ask_count(),
        total_turn_count: log.total_turn_count(),
        tool_call_count: log.tool_call_count(),
        elapsed_total_ms: log.elapsed_total_ms(),
        usage: log.cumulative_usage(),
        live_guards,
    };
    ok_response(request.id, to_value_or_null(resp))
}

pub fn handle_respond_to_input_required(
    request: Request<Value>,
    sessions: Sessions,
) -> Response<Value> {
    let params: RespondToInputRequiredRequest = ok_or_respond!(
        serde_json::from_value(request.params.clone()),
        request.id,
        codes::INVALID_PARAMS,
        "respond_to_input_required: invalid params"
    );

    // Look up the pending oneshot; if found, send the decision.
    let sender_opt = sessions.take_pending_approval(&params.session_id, &params.request_id);
    let accepted = match sender_opt {
        Some(sender) => sender.send(params.decision).is_ok(),
        None => false,
    };
    let resp = RespondToInputRequiredResponse { accepted };
    ok_response(request.id, to_value_or_null(resp))
}

pub async fn handle_close_session(request: Request<Value>, sessions: Sessions) -> Response<Value> {
    let params: CloseSessionRequest = ok_or_respond!(
        serde_json::from_value(request.params.clone()),
        request.id,
        codes::INVALID_PARAMS,
        "close_session: invalid params"
    );

    // Emit SessionClosed into the log BEFORE removing the session
    // from the registry — once removed, the log handle is dropped.
    // In-memory ONLY (mu-lazy-session-rehydration-bh4f, gpt-5.5 review):
    // close must not lazily resurrect a read-only ghost from disk just to
    // append a no-op SessionClosed to it. An unloaded past session has
    // nothing to close — `remove` below returns false, which is correct.
    if let Some(log) = sessions.event_log_in_memory(&params.session_id) {
        log.append(EventActor::System, EventPayload::SessionClosed);
    }

    // mu-dialogue-inbound-wakeup: tear the session down deterministically —
    // signal its dialogue poller (if any) and await the task — instead of
    // dropping it and relying on the loop's input channel closing. The
    // sessions mutex is never held across the await (see `remove_with_teardown`).
    let removed = sessions.remove_with_teardown(&params.session_id).await;
    let resp = CloseSessionResponse { closed: removed };
    ok_response(request.id, to_value_or_null(resp))
}

/// Lists sessions known to the live daemon: in-memory live/worker sessions,
/// any past session already lazily cached (via `event_log`), plus peers when
/// `include_remote` is set. By design (mu-lazy-session-rehydration-bh4f) this
/// does NOT bulk-scan disk — the daemon no longer rehydrates every log at
/// startup, so a past session won't appear here until it's been addressed.
/// Cheap offline enumeration of ALL on-disk sessions (after a restart, to find
/// an id to `resume`/`recover`) is the standalone `mu list-sessions` command
/// (`crate::sessions_index::scan_session_index`), not this RPC. If a future
/// consumer needs past sessions surfaced through this RPC, wire that scan in
/// here behind a filter flag rather than reviving the startup bulk-load.
pub async fn handle_session_list(
    request: Request<Value>,
    discovery: Arc<dyn SessionDiscovery>,
) -> Response<Value> {
    let params: SessionListRequest = ok_or_respond!(
        serde_json::from_value(request.params.clone()),
        request.id,
        codes::INVALID_PARAMS,
        "session.list: invalid params"
    );
    let filter = params.filter.unwrap_or_default();
    let now_ms = super::super::discovery::now_unix_ms();
    match discovery.list(&filter).await {
        Ok(sessions) => {
            let resp = SessionListResponse {
                sessions,
                snapshot_at_unix_ms: now_ms,
                failed_peers: Vec::new(),
            };
            ok_response(request.id, to_value_or_null(resp))
        }
        Err(crate::serve::discovery::DiscoveryError::PartialFailure {
            local,
            failed_peers,
        }) => {
            // INV-2: local results survive a peer outage. Surface
            // failed_peers so the client can decide whether to retry
            // or warn.
            let resp = SessionListResponse {
                sessions: local,
                snapshot_at_unix_ms: now_ms,
                failed_peers,
            };
            ok_response(request.id, to_value_or_null(resp))
        }
        Err(crate::serve::discovery::DiscoveryError::Backend(msg)) => err_response(
            request.id,
            codes::INTERNAL_ERROR,
            format!("session.list: backend error: {msg}"),
        ),
    }
}

pub fn handle_session_events(request: Request<Value>, sessions: Sessions) -> Response<Value> {
    let params: SessionEventsRequest = ok_or_respond!(
        serde_json::from_value(request.params.clone()),
        request.id,
        codes::INVALID_PARAMS,
        "session.events: invalid params"
    );
    let log = some_or_respond!(
        sessions.event_log(&params.session_id),
        request.id,
        codes::INVALID_PARAMS,
        format!("session not found: {}", params.session_id)
    );
    match session_events_page(&log.snapshot(), &params) {
        Ok(resp) => ok_response(request.id, to_value_or_null(resp)),
        Err(message) => err_response(
            request.id,
            codes::INVALID_PARAMS,
            format!("session.events: {message}"),
        ),
    }
}

/// One `session.events` page over a snapshot of the log. Shared with
/// `session.join`, whose page is exactly the `from_end` one.
fn session_events_page(
    all: &[SessionEvent],
    params: &SessionEventsRequest,
) -> Result<SessionEventsResponse, String> {
    if params.from_end && params.before_event_id.is_some() {
        return Err("from_end and before_event_id are exclusive".to_string());
    }
    let backward = params.from_end || params.before_event_id.is_some();
    // 0 means the default, as documented on `SessionEventsRequest::limit`.
    let limit = params
        .limit
        .filter(|&l| l > 0)
        .unwrap_or(200)
        .clamp(1, 5000) as usize;
    let after = params.after_event_id.unwrap_or(0);
    let before = params.before_event_id.unwrap_or(u64::MAX);
    let kinds_filter: std::collections::HashSet<String> =
        params.kinds_filter.iter().cloned().collect();
    let wanted =
        |ev: &SessionEvent| kinds_filter.is_empty() || kinds_filter.contains(ev.payload.kind_str());

    let matching: Vec<&SessionEvent> = all
        .iter()
        .filter(|e| e.id > after && e.id < before && wanted(e))
        .collect();
    // Forward takes the oldest `limit` of the window, backward the
    // newest; either way the page is in ascending id order.
    let (page, prev_event_id) = if backward {
        let start = matching.len().saturating_sub(limit);
        (&matching[start..], (start > 0).then(|| matching[start].id))
    } else {
        (&matching[..matching.len().min(limit)], None)
    };
    // Anything matching newer than the page — including at or past
    // `before` — means the page is not the end of the log.
    let newest_seen = match page.last() {
        Some(ev) => ev.id,
        None if backward => before.saturating_sub(1),
        None => after,
    };
    let end_of_log = !all.iter().any(|e| e.id > newest_seen && wanted(e));

    // Best-effort: skip unserialisable events rather than failing the
    // whole page. Cursors come from the page's ids, so a skipped event
    // is not asked for again.
    let events_json: Vec<Value> = page
        .iter()
        .filter_map(|ev| serde_json::to_value(ev).ok())
        .collect();
    let next_event_id = if end_of_log {
        None
    } else {
        page.last().map(|e| e.id)
    };
    Ok(SessionEventsResponse {
        events: events_json,
        next_event_id,
        prev_event_id,
        end_of_log,
    })
}

/// `session.approvals.list` (spec mu-051 §8): the open approval prompts on
/// this daemon, or one session's, for a client that does not read the
/// `mu_approvals` bucket. The same list the registry writes there. A
/// `session_id` the daemon has never heard of is an error, so a mistyped
/// id is not read as "nothing waiting"; a closed session lists nothing.
pub fn handle_session_approvals_list(
    request: Request<Value>,
    sessions: Sessions,
    daemon_info: &DaemonInfo,
) -> Response<Value> {
    let params: SessionApprovalsListRequest = ok_or_respond!(
        serde_json::from_value(request.params.clone()),
        request.id,
        codes::INVALID_PARAMS,
        "session.approvals.list: invalid params"
    );
    if let Some(sid) = params.session_id.as_deref() {
        if sessions.event_log(sid).is_none() {
            return err_response(
                request.id,
                codes::INVALID_PARAMS,
                format!("session not found: {sid}"),
            );
        }
    }
    let resp = SessionApprovalsListResponse {
        approvals: sessions
            .open_approval_infos(daemon_info.daemon_id(), params.session_id.as_deref()),
    };
    ok_response(request.id, to_value_or_null(resp))
}

/// `session.join` (spec mu-051 §9): the newest page plus the session's
/// state, for a client that subscribed to the session's stream first. The
/// page is read before the state is derived, so the state is never older
/// than the page; `last_event_id` is where the stream takes over.
pub fn handle_session_join(
    request: Request<Value>,
    sessions: Sessions,
    daemon_info: &DaemonInfo,
) -> Response<Value> {
    let params: SessionJoinRequest = ok_or_respond!(
        serde_json::from_value(request.params.clone()),
        request.id,
        codes::INVALID_PARAMS,
        "session.join: invalid params"
    );
    let log = some_or_respond!(
        sessions.event_log(&params.session_id),
        request.id,
        codes::INVALID_PARAMS,
        format!("session not found: {}", params.session_id)
    );
    let all = log.snapshot();
    let page = match session_events_page(
        &all,
        &SessionEventsRequest {
            session_id: params.session_id.clone(),
            after_event_id: None,
            before_event_id: None,
            from_end: true,
            limit: params.limit,
            kinds_filter: Vec::new(),
        },
    ) {
        Ok(page) => page,
        Err(message) => {
            return err_response(
                request.id,
                codes::INTERNAL_ERROR,
                format!("session.join: {message}"),
            )
        }
    };
    let parent = sessions
        .snapshot_for_listing()
        .into_iter()
        .find(|(sid, _, _)| *sid == params.session_id)
        .and_then(|(_, _, parent)| parent);
    let resp = SessionJoinResponse {
        session: crate::serve::discovery::derive_session_info(
            &params.session_id,
            &log,
            parent,
            daemon_info.daemon_id(),
        ),
        events: page.events,
        prev_event_id: page.prev_event_id,
        last_event_id: all.last().map(|e| e.id),
    };
    ok_response(request.id, to_value_or_null(resp))
}

/// mu-036 Phase B: session.start_autonomous handler.
///
/// Validates the session exists and that its capability includes
/// `AutonomyCapability::Allowed` (INV-1 enforcement). On pass, sends
/// `AgentInput::StartAutonomous { goal, options }` into the session's
/// input channel; the agent loop transitions into `RunMode::Autonomous`
/// and drives the iteration cycle. Bounds (`max_iterations`,
/// `max_wall_clock_ms`, `max_total_tool_calls_in_autonomy`) are read
/// from the session's `Capability` at every iteration boundary, NOT
/// from `options` — INV-2 (options can narrow but never widen).
pub async fn handle_start_autonomous(
    request: Request<Value>,
    sessions: Sessions,
) -> Response<Value> {
    use mu_core::capability::AutonomyCapability;

    let params: StartAutonomousRequest = ok_or_respond!(
        serde_json::from_value(request.params.clone()),
        request.id,
        codes::INVALID_PARAMS,
        "session.start_autonomous: invalid params"
    );

    let cap_handle = some_or_respond!(
        sessions.capability(&params.session_id),
        request.id,
        codes::INVALID_PARAMS,
        format!(
            "session.start_autonomous: session not found: {}",
            params.session_id
        )
    );
    let cap_snapshot = cap_handle
        .lock()
        .map(|c| c.clone())
        .unwrap_or_else(|_| Default::default());
    if matches!(cap_snapshot.autonomy, AutonomyCapability::Disallowed) {
        return err_response(
            request.id,
            codes::INVALID_PARAMS,
            "session.start_autonomous: session capability has \
             autonomy: Disallowed (INV-1; default for sessions \
             created via create_session)"
                .to_string(),
        );
    }
    let tx = match sessions.claim_autonomy_start(&params.session_id) {
        Ok(tx) => tx,
        Err(AutonomyClaimError::Missing) => {
            return err_response(
                request.id,
                codes::INVALID_PARAMS,
                format!(
                    "session.start_autonomous: session not found: {}",
                    params.session_id
                ),
            );
        }
        Err(AutonomyClaimError::AlreadyActive) => {
            return err_response(
                request.id,
                codes::INVALID_PARAMS,
                format!(
                    "session.start_autonomous: session {} is already running autonomously",
                    params.session_id
                ),
            );
        }
    };

    match tx
        .send(AgentInput::StartAutonomous {
            goal: params.goal,
            options: params.options,
        })
        .await
    {
        Ok(_) => {
            let resp = StartAutonomousResponse { accepted: true };
            ok_response(request.id, to_value_or_null(resp))
        }
        Err(_) => {
            sessions.set_autonomy_active(&params.session_id, false);
            err_response(
                request.id,
                codes::INTERNAL_ERROR,
                "session.start_autonomous: session loop has terminated",
            )
        }
    }
}

/// mu-036 Phase C (mu-7zn): session.schedule_wakeup handler.
///
/// Validates that exactly one of `wake_at_unix_ms` / `sleep_for_ms`
/// is set and that the session's capability grants
/// `allow_schedule_wakeup` (INV-1), resolves the relative
/// `sleep_for_ms` to an absolute wall-clock instant, then sends
/// `AgentInput::ScheduleWakeup` into the session's input channel.
/// The agent loop parks itself in `RunMode::Sleeping` and resumes the
/// autonomous run at iteration N+1 on wake (INV-5: no model/tool
/// budget consumed while parked).
pub async fn handle_schedule_wakeup(
    request: Request<Value>,
    sessions: Sessions,
) -> Response<Value> {
    use mu_core::capability::AutonomyCapability;

    let params: ScheduleWakeupRequest = ok_or_respond!(
        serde_json::from_value(request.params.clone()),
        request.id,
        codes::INVALID_PARAMS,
        "session.schedule_wakeup: invalid params"
    );
    if params.wake_at_unix_ms.is_some() == params.sleep_for_ms.is_some() {
        return err_response(
            request.id,
            codes::INVALID_PARAMS,
            "session.schedule_wakeup: exactly one of wake_at_unix_ms / \
             sleep_for_ms must be set"
                .to_string(),
        );
    }
    let cap_handle = some_or_respond!(
        sessions.capability(&params.session_id),
        request.id,
        codes::INVALID_PARAMS,
        format!(
            "session.schedule_wakeup: session not found: {}",
            params.session_id
        )
    );
    let cap_snapshot = cap_handle
        .lock()
        .map(|c| c.clone())
        .unwrap_or_else(|_| Default::default());
    let allowed_wakeup = match cap_snapshot.autonomy {
        AutonomyCapability::Allowed {
            allow_schedule_wakeup,
            ..
        } => allow_schedule_wakeup,
        AutonomyCapability::Disallowed => false,
    };
    if !allowed_wakeup {
        return err_response(
            request.id,
            codes::INVALID_PARAMS,
            "session.schedule_wakeup: session capability does not permit \
             schedule_wakeup (AutonomyCapability::Disallowed, or Allowed \
             with allow_schedule_wakeup: false)"
                .to_string(),
        );
    }

    // Resolve to an absolute wall-clock wake time. `sleep_for_ms` is
    // relative to now; `wake_at_unix_ms` is already absolute. The
    // exactly-one invariant above guarantees one branch is taken.
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let scheduled_for_unix_ms = match (params.wake_at_unix_ms, params.sleep_for_ms) {
        (Some(at), None) => at,
        (None, Some(sleep)) => now_ms.saturating_add(sleep),
        // Unreachable given the exactly-one check above.
        _ => now_ms,
    };

    let sender = sessions.input_sender(&params.session_id);
    match sender {
        None => err_response(
            request.id,
            codes::INVALID_PARAMS,
            format!(
                "session.schedule_wakeup: session not found: {}",
                params.session_id
            ),
        ),
        Some(tx) => {
            match tx
                .send(AgentInput::ScheduleWakeup {
                    wake_at_unix_ms: scheduled_for_unix_ms,
                    reason: params.reason,
                })
                .await
            {
                Ok(_) => {
                    let resp = ScheduleWakeupResponse {
                        accepted: true,
                        scheduled_for_unix_ms,
                    };
                    ok_response(request.id, to_value_or_null(resp))
                }
                Err(_) => err_response(
                    request.id,
                    codes::INTERNAL_ERROR,
                    "session.schedule_wakeup: session loop has terminated",
                ),
            }
        }
    }
}

/// mu-k56u: swap the provider+model on a live session between turns.
pub async fn handle_set_route(
    request: Request<Value>,
    sessions: Sessions,
    factory: ProviderFactory,
    daemon_info: DaemonInfo,
) -> Response<Value> {
    let params: SetRouteRequest = ok_or_respond!(
        serde_json::from_value(request.params),
        request.id,
        codes::INVALID_PARAMS,
        "invalid set_route params"
    );

    let (kind_str, model_str) = (params.provider.provider_name(), params.provider.model());

    let catalog = daemon_info.route_catalog();
    if catalog.find(kind_str, model_str).is_none() {
        let available: Vec<String> = catalog
            .configured_entries()
            .filter(|e| e.provider_kind.as_ref() == kind_str)
            .map(|e| e.model.to_string())
            .collect();
        let suggestion = if available.is_empty() {
            format!("no configured models for provider {kind_str}")
        } else {
            format!("available models for {kind_str}: {}", available.join(", "))
        };
        return err_response(
            request.id,
            codes::INVALID_PARAMS,
            format!("unknown route {kind_str}/{model_str}. {suggestion}"),
        );
    }

    // mu-f1a0: a live route swap must preserve the session's cache
    // TTL tier — silently dropping an interactive session to 5m on a
    // model switch would re-introduce the expiry re-pays the tier
    // exists to prevent.
    let route_ttl = sessions.cache_ttl(&params.session_id).unwrap_or_default();
    let provider = ok_or_respond!(
        factory(&params.provider, route_ttl),
        request.id,
        codes::INTERNAL_ERROR,
        "could not build provider"
    );

    let input_tx = some_or_respond!(
        sessions.input_sender(&params.session_id),
        request.id,
        codes::INVALID_PARAMS,
        format!("session not found: {}", params.session_id)
    );

    // Resolve the NEW model's context limits before the switch so we can
    // re-record them; the catalog lookup above already proved the route
    // exists.
    // mu-ub6q: both route-derived compaction budgets (soft limit and
    // output reservation) ride on the switch input below so the loop
    // applies them together for the model now in force.
    let (context_soft_limit, context_hard_limit, max_output_tokens) =
        resolve_context_limits(&daemon_info, kind_str, model_str);

    // mu-ub6q: carry BOTH route-derived compaction budgets on the switch
    // input so the loop applies them in one handler — no window where a
    // turn sees the new reservation paired with the old soft limit.
    let input = AgentInput::SwitchProvider {
        provider,
        provider_kind: Arc::from(kind_str),
        model: Arc::from(model_str),
        max_output_tokens: max_output_tokens.unwrap_or(0) as usize,
        context_soft_limit: context_soft_limit.unwrap_or(0),
        context_hard_limit: context_hard_limit.unwrap_or(0),
    };

    if input_tx.send(input).await.is_err() {
        return err_response(
            request.id,
            codes::INTERNAL_ERROR,
            "session agent loop has terminated".to_string(),
        );
    }

    // Re-record the resolved config for the new model so `context_limits()`
    // (and thus the status meter + compaction trigger) tracks the switch.
    // A backward scan means this shadows the creation-time snapshot. The
    // loop separately logs ProviderSwitched for provider/model identity;
    // this carries the limits that event's reserved fields don't yet.
    // Skip when the new route has no soft limit (nothing truthful to say).
    //
    // mu-a79g — ordering rationale (ci-aipr panel raised this, conceded on
    // convergence): this append intentionally FOLLOWS `input_tx.send` above
    // and is guarded on it — we record the snapshot only for a switch the
    // loop actually accepted (a send failure returns early, recording
    // nothing). A reviewer may flag that a config effect can precede its
    // durable snapshot (the loop could emit a CompactionAssembly using the
    // new `max_output` reserve before this event lands). That is NOT a
    // source-of-truth gap: CompactionAssembly is self-describing — it
    // carries the predicted/threshold/output_reserve it fired on, so
    // reconstructing a compaction never depends on correlating it with this
    // snapshot. This snapshot serves the status/config seam (the model's
    // current budget), not per-compaction interpretation. The inverse order
    // (append-first) would be worse: it would record config for a switch
    // that may never be delivered.
    if let (Some(soft), Some(log)) = (context_soft_limit, sessions.event_log(&params.session_id)) {
        log.append(
            EventActor::System,
            EventPayload::SessionConfigResolved {
                context_soft_limit: soft,
                context_hard_limit,
                // mu-a79g: the new model's output budget tracks the
                // switch, mirroring the reservation the SwitchProvider
                // handler just applied above.
                max_output_tokens,
            },
        );
    }

    // mu-ub6q: the LIVE soft-limit atomic is updated by the agent loop's
    // SwitchProvider handler (carrying context_soft_limit above), in the
    // same step it applies the output reservation — so the two halves of
    // the effective compaction trigger move together and a queued turn
    // can't observe a half-updated pair. (set_config still updates the
    // atomic daemon-side; this is the switch path.)

    ok_response(
        request.id,
        serde_json::to_value(SetRouteResponse {
            provider_kind: kind_str.to_owned(),
            model: model_str.to_owned(),
        })
        .unwrap_or_default(),
    )
}

// ── generic config-plane handlers (mu-context-limits-wire phase 2) ───
//
// `session.get_config` / `session.set_config` are generic key→value
// messages; this is the daemon-side REGISTRY of addressable keys. The
// wire types never change as keys are added — only this module does.
// Both are gated on the session's `ConfigCapability` axis.

/// The config keys this daemon understands. A finite, explicit set —
/// adding one is a match arm in [`read_config_key`]/[`apply_config_entry`],
/// never a new wire message (that's the "don't hardcode the threshold as
/// THE update event" requirement: the message is generic, the keys are
/// data).
mod config_keys {
    /// The context soft limit (= compaction trigger). Read **and** write.
    pub const SOFT_LIMIT: &str = "context.soft_limit";
    /// The model's hard context ceiling. Read-only at session scope
    /// (tune per-model in models.toml).
    pub const HARD_LIMIT: &str = "context.hard_limit";
    /// Current context fill (last call's input tokens). Read-only.
    pub const USED_TOKENS: &str = "context.used_tokens";

    // mu-0x5i: the `[index]` capability-hint tunables, live per session.
    // Keys are `<toml section>.<toml key>` so what an operator types at
    // `/config` is the same name they'd put in config.toml — one
    // vocabulary, not two.
    /// Whether per-turn capability hints (and the unknown-tool
    /// suggestion) are on. Read/write.
    pub const DISCOVER_INJECTION: &str = "index.discover_injection";
    /// Top-N entries per injected hint. Read/write.
    pub const DISCOVER_INJECTION_LIMIT: &str = "index.discover_injection_limit";
    /// Relevance floor as a fraction of the turn's best hit. Read/write.
    pub const DISCOVER_INJECTION_MIN_SCORE_RATIO: &str = "index.discover_injection_min_score_ratio";
    /// Rank injected hints semantically (local embedder only). Read/write.
    pub const DISCOVER_INJECTION_SEMANTIC: &str = "index.discover_injection_semantic";

    /// Every key returned for the explicit `"*"` whole-config request.
    pub const ALL_READABLE: &[&str] = &[
        SOFT_LIMIT,
        HARD_LIMIT,
        USED_TOKENS,
        DISCOVER_INJECTION,
        DISCOVER_INJECTION_LIMIT,
        DISCOVER_INJECTION_MIN_SCORE_RATIO,
        DISCOVER_INJECTION_SEMANTIC,
    ];
}

// Liberal scalar coercion for `session.set_config` values (mu-0x5i).
// A `/config` line is typed by a human and arrives through whatever the
// frontend guessed, so `true`, `"true"`, and `1` all mean true. The
// daemon owns the type, not the transport — being strict here would
// just push identical parsing into every frontend.

fn as_bool(v: &Value) -> Option<bool> {
    match v {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => n.as_u64().and_then(|n| match n {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        }),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "yes" | "on" | "1" => Some(true),
            "false" | "no" | "off" | "0" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn as_u64(v: &Value) -> Option<u64> {
    match v {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn as_f64(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// Read one key's current value. `None` ⇒ unknown key (omitted from the
/// response — the daemon never volunteers a value that wasn't asked for).
/// `Some(Value::Null)` ⇒ a known key with no value yet.
fn read_config_key(
    log: &SessionEventLog,
    hints: Option<&LiveHintConfig>,
    key: &str,
) -> Option<Value> {
    let (soft, hard) = log
        .context_limits()
        .map_or((None, None), |(s, h, _max_output)| (Some(s), h));
    match key {
        config_keys::SOFT_LIMIT => Some(soft.map_or(Value::Null, Value::from)),
        config_keys::HARD_LIMIT => Some(hard.map_or(Value::Null, Value::from)),
        config_keys::USED_TOKENS => Some(log.live_usage().1.map_or(Value::Null, Value::from)),
        // A `--bare` session is not wired for injection, so these read
        // Null rather than being omitted: "asked, and the answer is
        // nothing" is a different fact from "no such key".
        config_keys::DISCOVER_INJECTION => {
            Some(hints.map_or(Value::Null, |h| Value::from(h.enabled())))
        }
        config_keys::DISCOVER_INJECTION_LIMIT => {
            Some(hints.map_or(Value::Null, |h| Value::from(h.limit())))
        }
        config_keys::DISCOVER_INJECTION_MIN_SCORE_RATIO => {
            Some(hints.map_or(Value::Null, |h| Value::from(h.min_score_ratio())))
        }
        config_keys::DISCOVER_INJECTION_SEMANTIC => {
            Some(hints.map_or(Value::Null, |h| Value::from(h.semantic())))
        }
        _ => None,
    }
}

/// `session.get_config` — read named keys. Gated on `ConfigCapability`
/// (needs ≥ ReadOnly). Returns ONLY the requested keys; the sentinel
/// `"*"` (explicit) expands to every readable key.
pub async fn handle_get_config(request: Request<Value>, sessions: Sessions) -> Response<Value> {
    let params: GetConfigRequest = ok_or_respond!(
        serde_json::from_value(request.params),
        request.id,
        codes::INVALID_PARAMS,
        "invalid get_config params"
    );
    let cap = some_or_respond!(
        sessions.capability(&params.session_id),
        request.id,
        codes::INVALID_PARAMS,
        format!(
            "session.get_config: session not found: {}",
            params.session_id
        )
    );
    let can_read = cap.lock().map(|c| c.config.can_read()).unwrap_or(false);
    if !can_read {
        return err_response(
            request.id,
            codes::AUTH_DENIED,
            "session.get_config: capability denies config read (config = none)".to_string(),
        );
    }
    let log = some_or_respond!(
        sessions.event_log(&params.session_id),
        request.id,
        codes::INVALID_PARAMS,
        format!(
            "session.get_config: session not found: {}",
            params.session_id
        )
    );

    let keys: Vec<String> = if params.keys.iter().any(|k| k == GetConfigRequest::ALL) {
        config_keys::ALL_READABLE
            .iter()
            .map(|s| s.to_string())
            .collect()
    } else {
        params.keys.clone()
    };
    let hints = sessions.live_discover_hints(&params.session_id);
    let mut values = std::collections::BTreeMap::new();
    for key in keys {
        if let Some(v) = read_config_key(&log, hints.as_deref(), &key) {
            values.insert(key, v);
        }
        // Unknown keys are silently omitted: never return more than asked.
    }
    ok_response(request.id, to_value_or_null(GetConfigResponse { values }))
}

/// `session.set_config` — write named keys. Gated on `ConfigCapability`
/// (needs ReadWrite). Each entry validated + applied independently; the
/// response reports per-key success/failure. The `context.soft_limit`
/// key records a `SessionConfigResolved` event (so the status meter
/// reflects it) AND pushes `AgentInput::SetContextSoftLimit` to the live
/// loop (so compaction uses it) — one change, both halves, via the event
/// path.
pub async fn handle_set_config(request: Request<Value>, sessions: Sessions) -> Response<Value> {
    let params: SetConfigRequest = ok_or_respond!(
        serde_json::from_value(request.params),
        request.id,
        codes::INVALID_PARAMS,
        "invalid set_config params"
    );
    let cap = some_or_respond!(
        sessions.capability(&params.session_id),
        request.id,
        codes::INVALID_PARAMS,
        format!(
            "session.set_config: session not found: {}",
            params.session_id
        )
    );
    let can_write = cap.lock().map(|c| c.config.can_write()).unwrap_or(false);
    if !can_write {
        return err_response(
            request.id,
            codes::AUTH_DENIED,
            "session.set_config: capability denies config write (config != read_write)".to_string(),
        );
    }
    let log = some_or_respond!(
        sessions.event_log(&params.session_id),
        request.id,
        codes::INVALID_PARAMS,
        format!(
            "session.set_config: session not found: {}",
            params.session_id
        )
    );
    let live_soft_limit = some_or_respond!(
        sessions.live_context_soft_limit(&params.session_id),
        request.id,
        codes::INVALID_PARAMS,
        format!(
            "session.set_config: session not found: {}",
            params.session_id
        )
    );

    let hints = sessions.live_discover_hints(&params.session_id);
    let mut applied = Vec::new();
    let mut rejected = Vec::new();
    for entry in params.entries {
        let key = entry.key;
        let value = entry.value;
        let result: Result<Value, String> = match key.as_str() {
            config_keys::SOFT_LIMIT => match value.as_u64() {
                Some(tokens) if tokens > 0 => {
                    // Two halves of one change: (1) update the live cell
                    // the agent loop reads at its next compaction check
                    // (no restart); (2) record a SessionConfigResolved
                    // event so the status meter reflects the same value.
                    // Both flow from this one write.
                    live_soft_limit.store(tokens, Ordering::Relaxed);
                    // mu-a79g: this seam has no route catalog, so carry
                    // BOTH the hard limit and the output budget forward
                    // from the latest recorded snapshot — otherwise a
                    // soft-limit change would silently drop max_output and
                    // the effective compaction point would stop being
                    // reconstructable from the event stream.
                    let (hard, max_output) = log
                        .context_limits()
                        .map_or((None, None), |(_, h, m)| (h, m));
                    log.append(
                        EventActor::System,
                        EventPayload::SessionConfigResolved {
                            context_soft_limit: tokens,
                            context_hard_limit: hard,
                            max_output_tokens: max_output,
                        },
                    );
                    Ok(Value::from(tokens))
                }
                _ => Err("context.soft_limit expects a positive integer token count".to_string()),
            },
            config_keys::HARD_LIMIT | config_keys::USED_TOKENS => Err("read-only key".to_string()),
            // mu-0x5i: capability-hint tunables. Writes land in the cell
            // the running loop reads, so they apply from the next turn —
            // which is the point: finding a usable `min_score_ratio`
            // shouldn't cost a daemon restart per attempt.
            config_keys::DISCOVER_INJECTION
            | config_keys::DISCOVER_INJECTION_LIMIT
            | config_keys::DISCOVER_INJECTION_MIN_SCORE_RATIO
            | config_keys::DISCOVER_INJECTION_SEMANTIC => match hints.as_deref() {
                None => Err("capability hints are not wired for this session (--bare); \
                     nothing to set"
                    .to_string()),
                Some(h) => match key.as_str() {
                    config_keys::DISCOVER_INJECTION => match as_bool(&value) {
                        Some(b) => {
                            h.set_enabled(b);
                            Ok(Value::from(b))
                        }
                        None => Err(format!(
                            "{} expects a boolean",
                            config_keys::DISCOVER_INJECTION
                        )),
                    },
                    config_keys::DISCOVER_INJECTION_SEMANTIC => match as_bool(&value) {
                        Some(b) => {
                            h.set_semantic(b);
                            Ok(Value::from(b))
                        }
                        None => Err(format!(
                            "{} expects a boolean",
                            config_keys::DISCOVER_INJECTION_SEMANTIC
                        )),
                    },
                    config_keys::DISCOVER_INJECTION_LIMIT => match as_u64(&value) {
                        Some(n) if n > 0 => {
                            h.set_limit(n as usize);
                            Ok(Value::from(n))
                        }
                        _ => Err(format!(
                            "{} expects a positive integer",
                            config_keys::DISCOVER_INJECTION_LIMIT
                        )),
                    },
                    _ => match as_f64(&value) {
                        // Rejected rather than clamped: a typed-in 50
                        // meaning "50%" must not silently become 1.0 and
                        // look like it worked.
                        Some(r) if (0.0..=1.0).contains(&r) => {
                            h.set_min_score_ratio(r);
                            Ok(Value::from(r))
                        }
                        _ => Err(format!(
                            "{} expects a fraction between 0.0 and 1.0 \
                             (it is a ratio of the turn's best hit, not a percent)",
                            config_keys::DISCOVER_INJECTION_MIN_SCORE_RATIO
                        )),
                    },
                },
            },
            _ => Err("unknown config key".to_string()),
        };
        match result {
            Ok(value) => applied.push(ConfigApplied { key, value }),
            Err(reason) => rejected.push(ConfigRejected { key, reason }),
        }
    }
    ok_response(
        request.id,
        to_value_or_null(SetConfigResponse { applied, rejected }),
    )
}

// ── mu-slat: spawn_worker ────────────────────────────────────────────

pub async fn handle_spawn_worker(
    request: Request<Value>,
    sessions: Sessions,
    daemon_info: DaemonInfo,
) -> Response<Value> {
    let req: SpawnWorkerRequest = ok_or_respond!(
        serde_json::from_value(request.params),
        request.id,
        codes::INVALID_PARAMS,
        "bad SpawnWorkerRequest"
    );

    let parent_capability = req
        .parent_session_id
        .as_deref()
        .and_then(|id| sessions.capability(id))
        .and_then(|cap| cap.lock().ok().map(|c| c.clone()));
    let config = crate::serve::worker::SpawnWorkerConfig {
        prompt: req.prompt.clone(),
        provider: req.provider,
        model: req.model,
        worker_name: req.worker_name,
        timeout_secs: req.timeout_secs,
        parent_session_id: req.parent_session_id,
        tools: crate::serve::worker::derive_child_tool_grant_from_capability(
            parent_capability.as_ref(),
        ),
    };

    match crate::serve::worker::spawn_worker(config, sessions, daemon_info).await {
        Ok(result) => {
            let resp = SpawnWorkerResponse {
                session_id: result.session_id,
                worker_name: result.worker_name,
            };
            ok_response(request.id, to_value_or_null(resp))
        }
        Err(e) => err_response(request.id, codes::INTERNAL_ERROR, e),
    }
}

/// Resolve a session's effective context limits in tokens — the single
/// place that turns config + route catalog into the
/// `(soft, hard, max_output)` triple — `(soft, hard)` recorded as
/// [`EventPayload::SessionConfigResolved`], `max_output` threaded to the
/// agent loop as compaction headroom (mu-ub6q). See
/// [`mu_core::session_status`] for what soft/hard mean.
///
/// - **hard**: the model's `context_hard_limit` from the exact provider
///   route when present, otherwise from the model catalog. The fallback matters
///   for direct provider/model sessions: a model can be configured in
///   `models.toml` without being a selectable route source.
/// - **soft** precedence (no magic constant): the global override
///   `[compaction] context_soft_limit` if set, else the model's per-model
///   `context_soft_limit`, else — as a last resort when a model declares
///   no soft budget — its `context_hard_limit`. `None` only when neither
///   the provider route nor the model catalog knows a limit; then there is no
///   meter denominator and no compaction trigger, which is the honest answer
///   rather than a guessed number.
fn resolve_context_limits(
    daemon_info: &DaemonInfo,
    provider_kind: &str,
    model: &str,
) -> (Option<u64>, Option<u64>, Option<u32>) {
    let route_catalog = daemon_info.route_catalog();
    let route = route_catalog.find(provider_kind, model);
    let model_settings = route_catalog.resolve_model_metadata(model);
    resolve_context_limits_from_metadata(
        daemon_info.config().compaction.context_soft_limit,
        route.map(|r| {
            (
                r.context_soft_limit,
                r.context_hard_limit,
                r.max_output_tokens,
            )
        }),
        &model_settings,
    )
}

/// Combine provider-aware route metadata with provider-independent model
/// metadata. An exact route wins field-by-field; the model catalog fills only
/// missing fields. This lets direct known models such as `gpt-5.6-sol` expose
/// truthful status/compaction limits without adding model-name conditionals
/// (mu-solo-direct-model-context-xgwt). Keeping this separate makes the
/// fallback testable without reading the operator's process-global
/// `models.toml`.
fn resolve_context_limits_from_metadata(
    soft_override: Option<usize>,
    route: Option<(Option<u64>, Option<u64>, Option<u32>)>,
    model: &mu_core::model_catalog::ResolvedModelSettings,
) -> (Option<u64>, Option<u64>, Option<u32>) {
    let (route_soft, route_hard, route_output) = route.unwrap_or((None, None, None));
    let model_soft = route_soft.or(model.context_soft_limit);
    let hard = route_hard.or(model.context_hard_limit);
    let max_output = route_output.or(model.max_output_tokens);
    let soft = soft_override.map(|v| v as u64).or(model_soft).or(hard);
    (soft, hard, max_output)
}

/// Resolve the per-session compaction policy from config, with legible
/// diagnostics. Closes mu-8bkf: the previous inline match wired only
/// `"heuristic"` and silently fell through to a no-op for every other
/// value — including the documented `"hash-and-summary"` — so a configured
/// soft-limit override produced no compaction with no signal.
fn resolve_compaction_policy(
    cfg: &mu_core::config::CompactionConfig,
) -> Option<Arc<dyn mu_core::context::compaction::CompactionPolicy>> {
    use mu_core::context::compaction::heuristic::SpanFamilyDropPolicy;
    let heuristic = || -> Arc<dyn mu_core::context::compaction::CompactionPolicy> {
        Arc::new(SpanFamilyDropPolicy::new())
    };
    match cfg.default_policy.as_str() {
        "heuristic" => {
            // `[compaction] context_soft_limit` is an optional GLOBAL
            // soft-limit override; None means the effective budget is each
            // model's per-model context_soft_limit (resolved at creation).
            tracing::info!(
                soft_limit_override = ?cfg.context_soft_limit,
                "compaction: heuristic span-family drop active"
            );
            Some(heuristic())
        }
        "hash-and-summary" | "hash_summary" => Some(resolve_hash_and_summary_policy(cfg)),
        other => {
            if !matches!(other, "no-compaction" | "none" | "") {
                tracing::warn!(
                    default_policy = %other,
                    "compaction: unknown default_policy; running with NO compaction \
                     (valid: heuristic, hash-and-summary, no-compaction)"
                );
            }
            if matches!(other, "no-compaction" | "none" | "") {
                // Every session has an effective soft limit (per-model or
                // the global override), so "no-compaction" means that
                // budget is observed by the meter but never acted on.
                tracing::warn!(
                    soft_limit_override = ?cfg.context_soft_limit,
                    default_policy = %other,
                    "compaction: default_policy is explicitly \"no-compaction\" — the \
                     context soft limit is shown in status but context will NOT be \
                     compacted when it is crossed. Remove the explicit no-compaction \
                     override to use the default heuristic policy, or set \
                     [compaction].default_policy = \"hash-and-summary\" for judge-backed \
                     compaction (mu-8bkf)."
                );
            }
            None
        }
    }
}

/// Build a [`HashAndSummaryPolicy`] from the `[compaction.judge]` section.
///
/// ## Judge selection (mu-kgu.11 walk)
///
/// Walk `cfg.judge.ranking` in order; the first entry whose `(provider, auth)`
/// can be constructed wins.  Construction goes through
/// [`crate::serve::factory::build_provider_from_selector`] — the same path
/// [`build_and_register_session`] uses — so there is no parallel provider-
/// construction surface.
///
/// ## Empty ranking vs all-unavailable
///
/// EMPTY `ranking` is the deliberate zero-config path: fall back to the
/// canned judge ([`mu_core::context::compaction::bench::KeepHalfJudge`]),
/// per the documented contract in `CompactionJudgeConfig` ("falls back to
/// its hard-coded canned judge (mu-kgu.3 behavior)") — `hash-and-summary`
/// works out-of-the-box with no model spend.
///
/// A NON-EMPTY ranking where every entry fails to construct is
/// configured-intent-failed: warn and degrade to the heuristic
/// span-family drop policy instead (the smarter no-model policy), never
/// a silent no-op. This function never fails — every path yields a
/// working policy.
fn resolve_hash_and_summary_policy(
    cfg: &mu_core::config::CompactionConfig,
) -> Arc<dyn mu_core::context::compaction::CompactionPolicy> {
    use std::time::Duration;

    use mu_core::context::compaction::bench::KeepHalfJudge;
    use mu_core::context::compaction::hash_summary::{HashAndSummaryPolicy, KeepListMode};
    use mu_core::context::compaction::provider_judge::ProviderJudge;
    use mu_core::context::CacheTtl;

    use crate::serve::factory::build_provider_from_selector;

    // Walk the ranking list; first constructible entry wins.
    let judge_provider: Option<Arc<dyn mu_core::agent::Provider>> =
        cfg.judge.ranking.iter().find_map(|entry| {
            // Map the ranking entry to a ProviderSelector.  Only the
            // currently-implemented provider kinds are attempted; an
            // unrecognised provider string is logged and skipped.
            let selector = ranking_entry_to_selector(entry)?;
            // mu-c9b2l: the compaction judge summarizes; it issues no tool
            // calls, so the streamed-tool-call byte cap has nothing to bound
            // here.
            match build_provider_from_selector(&selector, false, None, CacheTtl::default(), None) {
                Ok(p) => {
                    tracing::info!(
                        provider = %entry.provider,
                        model = %entry.model,
                        auth = %entry.auth,
                        "compaction: selected judge provider from ranking"
                    );
                    Some(p)
                }
                Err(e) => {
                    tracing::debug!(
                        provider = %entry.provider,
                        model = %entry.model,
                        auth = %entry.auth,
                        error = %e,
                        "compaction: ranking entry unavailable; trying next"
                    );
                    None
                }
            }
        });

    let output_mode = match cfg.judge.output_mode.as_str() {
        "hash_keep" | "hash" => KeepListMode::HashKeep,
        // Unset/unknown defaults to IndexKeep (mu-0fla): HashKeep makes
        // the judge transcribe N opaque hashes verbatim, which fails
        // fail-closed on large ropes (observed live on a 658-span log).
        // Reaching the transcription-prone mode now requires an explicit
        // "hash_keep". (The type-level KeepListMode::default() stays
        // HashKeep for back-compat; this production fallback overrides it.)
        _ => KeepListMode::IndexKeep,
    };

    let policy = match judge_provider {
        Some(provider) => {
            // Build ProviderJudge from the winning provider.
            let mut pj = ProviderJudge::new(provider);
            if cfg.judge.timeout_secs > 0 {
                pj = pj.with_timeout(Duration::from_secs(cfg.judge.timeout_secs));
            }
            tracing::info!(
                timeout_secs = cfg.judge.timeout_secs,
                output_mode = %cfg.judge.output_mode,
                "compaction: hash-and-summary policy active with live judge"
            );
            HashAndSummaryPolicy::new(Arc::new(pj)).with_output_mode(output_mode)
        }
        None => {
            // No provider available. Two distinct cases (mu-8bkf judge
            // round): EMPTY ranking is the deliberate zero-config path —
            // the config contract says fall back to the canned judge
            // (KeepHalfJudge: deterministic, no-network, keeps every
            // other span; mu-kgu.3 behavior). A NON-EMPTY ranking that
            // produced no judge is configured-intent-failed — degrade to
            // the heuristic span-family drop (the smarter no-model
            // policy), not the bench mock, and say so loudly.
            let ranking_count = cfg.judge.ranking.len();
            if ranking_count == 0 {
                tracing::info!(
                    output_mode = %cfg.judge.output_mode,
                    "compaction: hash-and-summary active with canned judge (no ranking \
                     configured; zero model spend)"
                );
                return Arc::new(
                    HashAndSummaryPolicy::new(Arc::new(KeepHalfJudge::new()))
                        .with_output_mode(output_mode),
                );
            }
            tracing::warn!(
                ranking_count,
                "compaction: all judge ranking entries unavailable; falling back to \
                 heuristic span-family drop (configure a constructible \
                 [compaction.judge] ranking entry to enable the judge)"
            );
            return Arc::new(mu_core::context::compaction::heuristic::SpanFamilyDropPolicy::new());
        }
    };

    Arc::new(policy)
}

/// Convert a [`mu_core::config::JudgeRankingEntry`] to a
/// [`mu_core::protocol::ProviderSelector`] for the compaction judge path.
///
/// Only provider kinds that `build_provider_from_selector` can actually
/// construct are attempted; others return `None` (the walk skips them).
fn ranking_entry_to_selector(
    entry: &mu_core::config::JudgeRankingEntry,
) -> Option<mu_core::protocol::ProviderSelector> {
    use mu_core::protocol::ProviderSelector;
    match entry.provider.as_str() {
        "anthropic" | "anthropic_api" | "anthropic-api" => Some(ProviderSelector::AnthropicApi {
            model: entry.model.clone(),
        }),
        "openrouter" => Some(ProviderSelector::Openrouter {
            model: entry.model.clone(),
        }),
        "openai_codex" | "openai-codex" | "codex" => Some(ProviderSelector::OpenaiCodex {
            model: entry.model.clone(),
        }),
        "ollama" => Some(ProviderSelector::Ollama {
            model: entry.model.clone(),
        }),
        other => {
            tracing::debug!(
                provider = %other,
                "compaction: judge ranking entry uses unsupported provider kind; skipping"
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    //! mu-u1ld phase B: verify that read-only queries against
    //! rehydrated sessions route through `Sessions::event_log(id)` and
    //! produce the same response shape as live sessions.
    //!
    //! Phase A added `insert_rehydrated` and made `event_log` consult
    //! both maps; the handlers below (`handle_session_stats`,
    //! `handle_session_events`) already go through that path. These
    //! tests pin that contract.

    /// mu-051 P8b: the declared approver picks the policy; config supplies
    /// the bounds; `deny_after_secs` belongs to an interactive approver.
    #[test]
    fn the_declared_approver_picks_the_approval_policy() {
        use super::{resolve_approval, ApprovalPolicy, Approver};
        let config = mu_core::config::SessionConfig {
            approval_timeout_secs: 45,
            ..Default::default()
        };
        assert_eq!(
            resolve_approval(None, None, &config),
            Ok(ApprovalPolicy::Bounded { secs: 45 })
        );
        assert_eq!(
            resolve_approval(Some(Approver::Nobody), None, &config),
            Ok(ApprovalPolicy::Refuse)
        );
        assert_eq!(
            resolve_approval(Some(Approver::Interactive), None, &config),
            Ok(ApprovalPolicy::Interactive {
                deny_after_secs: None
            })
        );
        assert_eq!(
            resolve_approval(Some(Approver::Interactive), Some(60), &config),
            Ok(ApprovalPolicy::Interactive {
                deny_after_secs: Some(60)
            })
        );
        let with_default = mu_core::config::SessionConfig {
            interactive_deny_after_secs: Some(600),
            ..Default::default()
        };
        assert_eq!(
            resolve_approval(Some(Approver::Interactive), None, &with_default),
            Ok(ApprovalPolicy::Interactive {
                deny_after_secs: Some(600)
            })
        );
        assert!(resolve_approval(None, Some(60), &config).is_err());
        assert!(resolve_approval(Some(Approver::Nobody), Some(60), &config).is_err());
    }

    /// mu-049: a role's ranks come straight from the roster, in rank
    /// order, with the seat keys the dispatchers use ignored.
    #[test]
    fn a_roles_ranks_are_read_from_the_roster_in_order() {
        let text = r#"
[coding]
max_turns = 40
[[coding.ranked]]
provider = "claude-oauth"
model = "claude-opus-4-8"
[[coding.ranked]]
provider = "openai-codex"
model = "gpt-6-astra"
tools = "read,grep"
focus = "anything"
[[coding.ranked]]
provider = "ollama"
model = "qwen"
endpoint = "http://box:11435"
lease = "card1"
"#;
        let ranks = parse_role_ranks(text, "coding").expect("ranks");
        let names: Vec<String> = ranks
            .iter()
            .map(|r| format!("{}/{}", r.provider, r.model))
            .collect();
        assert_eq!(
            names,
            vec![
                "claude-oauth/claude-opus-4-8",
                "openai-codex/gpt-6-astra",
                "ollama/qwen"
            ]
        );
        assert!(ranks[2].endpoint.is_some() && ranks[2].lease.is_some());
    }

    /// mu-049: an unknown role, a role with no ranks, and an unreadable
    /// roster are errors that refuse the session, each saying which.
    #[test]
    fn a_role_the_roster_cannot_answer_is_an_error() {
        let text =
            "[empty]\nmax_turns = 1\n[[coding.ranked]]\nprovider = \"openrouter\"\nmodel = \"m\"\n";
        assert_eq!(
            parse_role_ranks(text, "nope").err().unwrap(),
            "has no such role"
        );
        assert_eq!(
            parse_role_ranks(text, "empty").err().unwrap(),
            "lists no ranks for it"
        );
        assert!(parse_role_ranks("[[x", "coding")
            .err()
            .unwrap()
            .starts_with("is not a readable roster"));
        assert!(parse_role_ranks("[coding]\nranked = 3\n", "coding")
            .err()
            .unwrap()
            .starts_with("has a malformed role"));
    }

    /// mu-049: local ranks run under the dispatcher's lease/endpoint, so a
    /// session does not switch onto them in place; hosted ones it can.
    #[test]
    fn local_ranks_need_the_dispatcher() {
        assert!(rank_needs_the_dispatcher(&ProviderSelector::Ollama {
            model: "q".into()
        }));
        assert!(rank_needs_the_dispatcher(&ProviderSelector::Vllm {
            model: "q".into()
        }));
        assert!(!rank_needs_the_dispatcher(&ProviderSelector::Openrouter {
            model: "z-ai/glm".into()
        }));
        assert!(!rank_needs_the_dispatcher(&ProviderSelector::OpenaiCodex {
            model: "g".into()
        }));
    }

    use super::*;
    use mu_core::capability::ConfigCapability;
    use mu_core::event_log::SessionEventLog;
    use mu_core::protocol::JSONRPC_VERSION;
    use serde_json::json;

    // ── mu-context-limits-wire phase 2: config-plane handlers ────────

    /// Insert a minimal LIVE session (real input channel + event log +
    /// shared live soft-limit cell) so the config handlers have a target.
    fn insert_live_session(
        sessions: &Sessions,
        id: &str,
        cap: Capability,
    ) -> (Arc<SessionEventLog>, Arc<AtomicU64>) {
        let (log, live, _) = insert_live_session_with_hints(sessions, id, cap, None);
        (log, live)
    }

    /// mu-0x5i: like [`insert_live_session`], but wires the live
    /// capability-hint cell so the `index.*` config keys are addressable.
    /// `None` models a `--bare` session (never wired).
    fn insert_live_session_with_hints(
        sessions: &Sessions,
        id: &str,
        cap: Capability,
        hints: Option<Arc<LiveHintConfig>>,
    ) -> (
        Arc<SessionEventLog>,
        Arc<AtomicU64>,
        Option<Arc<LiveHintConfig>>,
    ) {
        let (input_tx, _input_rx) = tokio::sync::mpsc::channel(8);
        let log = Arc::new(SessionEventLog::new(id.to_string()));
        let live = Arc::new(AtomicU64::new(0));
        sessions.insert(
            id.to_string(),
            crate::serve::sessions::NewSession {
                input_tx,
                forwarder: tokio::spawn(async {}),
                agent: tokio::spawn(async {}),
                event_log: log.clone(),
                pending_approvals: Arc::new(Mutex::new(HashMap::new())),
                parent_session_id: None,
                capability: Arc::new(Mutex::new(cap)),
                cache_ttl: CacheTtl::default(),
                provider_status: Arc::new(Mutex::new(
                    crate::serve::provider_status::ProviderStatusTracker::new(),
                )),
                mailbox: Arc::new(crate::serve::mailbox::MailboxState::new()),
                status_watch: None,
                autonomy_active: Arc::new(AtomicBool::new(false)),
                live_context_soft_limit: live.clone(),
                live_discover_hints: hints.clone(),
            },
        );
        (log, live, hints)
    }

    fn cfg_req(method: &str, params: Value) -> Request<Value> {
        Request {
            jsonrpc: JSONRPC_VERSION.into(),
            id: json!(1),
            method: method.into(),
            params,
        }
    }

    #[test]
    fn direct_session_uses_known_model_metadata_without_a_route() {
        let model = mu_core::model_catalog::ResolvedModelSettings {
            context_soft_limit: Some(272_000),
            context_hard_limit: Some(1_000_000),
            max_output_tokens: Some(128_000),
            ..Default::default()
        };

        assert_eq!(
            resolve_context_limits_from_metadata(None, None, &model),
            (Some(272_000), Some(1_000_000), Some(128_000))
        );
    }

    #[test]
    fn exact_route_wins_and_model_metadata_fills_missing_fields() {
        let model = mu_core::model_catalog::ResolvedModelSettings {
            context_soft_limit: Some(272_000),
            context_hard_limit: Some(1_000_000),
            max_output_tokens: Some(128_000),
            ..Default::default()
        };
        let route = Some((Some(200_000), Some(900_000), None));

        assert_eq!(
            resolve_context_limits_from_metadata(None, route, &model),
            (Some(200_000), Some(900_000), Some(128_000))
        );
        assert_eq!(
            resolve_context_limits_from_metadata(Some(150_000), route, &model),
            (Some(150_000), Some(900_000), Some(128_000))
        );
    }

    /// mu-c9b2l: a model with no `[models.*]` entry and no matching
    /// `[model_rules.*]` prefix is sent the unknown-model output floor on
    /// every request. The session says so once, at creation, and names the
    /// entry that fixes it.
    #[test]
    fn mu_c9b2l_uncataloged_model_calls_out_the_output_floor() {
        // The DEFAULT catalog, never the operator's models.toml (mu-nzxa).
        let catalog = mu_core::model_catalog::built_in();
        let unlisted = "some-future-model-v9";

        let event = catalog_gap_callout(
            &catalog,
            &ProviderSelector::Openrouter {
                model: unlisted.into(),
            },
        )
        .expect("an uncataloged model on the openai-chat wire is called out");
        let EventPayload::Callout {
            category,
            title,
            body,
            ..
        } = event
        else {
            panic!("expected a Callout payload");
        };
        assert_eq!(category, "warning");
        assert_eq!(title, "model not in the catalog");
        assert_eq!(body["provider"], "openrouter");
        assert_eq!(body["model"], unlisted);
        assert_eq!(body["max_tokens"], 4096);
        let fix = body["fix"].as_str().expect("fix is text");
        assert!(fix.contains(r#"[models."some-future-model-v9"]"#), "{fix}");
        assert!(fix.contains("max_output_tokens"), "{fix}");
        assert!(fix.contains("models.toml"), "{fix}");

        // A cataloged model states its own ceiling — nothing to report.
        assert!(catalog_gap_callout(
            &catalog,
            &ProviderSelector::Openrouter {
                model: "gpt-5".into()
            },
        )
        .is_none());

        // The Anthropic Messages wire sends the floor too, config-defined
        // endpoints included.
        assert!(catalog_gap_callout(
            &catalog,
            &ProviderSelector::AnthropicApi {
                model: unlisted.into()
            },
        )
        .is_some());
        assert!(catalog_gap_callout(
            &catalog,
            &ProviderSelector::Configured {
                name: "card1".into(),
                protocol: "anthropic-messages".into(),
                base_url: "http://127.0.0.1:11434".into(),
                api_key: String::new(),
                model: unlisted.into(),
                prompt_caching: None,
            },
        )
        .is_some());

        // The OpenAI Responses wire omits the field, so the server's own
        // model maximum applies and there is no floor to warn about.
        assert!(catalog_gap_callout(
            &catalog,
            &ProviderSelector::OpenaiApi {
                model: unlisted.into()
            },
        )
        .is_none());
        assert!(catalog_gap_callout(
            &catalog,
            &ProviderSelector::Configured {
                name: "lab".into(),
                protocol: "openai-responses".into(),
                base_url: "https://example.invalid".into(),
                api_key: String::new(),
                model: unlisted.into(),
                prompt_caching: None,
            },
        )
        .is_none());
    }

    #[test]
    fn unknown_direct_session_does_not_fabricate_context_limits() {
        assert_eq!(
            resolve_context_limits_from_metadata(
                None,
                None,
                &mu_core::model_catalog::ResolvedModelSettings::default(),
            ),
            (None, None, None)
        );
    }

    #[tokio::test]
    async fn ask_session_against_parked_autonomy_reports_wakeup_state() {
        let sessions = Sessions::new();
        let (log, _live) = insert_live_session(&sessions, "s-sleep", Capability::root());
        assert!(sessions.set_autonomy_active("s-sleep", true));
        log.append(
            EventActor::Agent,
            EventPayload::AutonomousScheduledWakeup {
                wake_at_unix_ms: 1_777_000_000_000,
                reason: "overnight CI".into(),
            },
        );

        let resp = handle_ask_session(
            cfg_req(
                AskSessionRequest::METHOD,
                json!({"session_id": "s-sleep", "user_message": "are you awake?"}),
            ),
            sessions,
            None,
        )
        .await;

        let Response::Err { error, .. } = resp else {
            panic!("expected parked ask rejection, got {resp:?}");
        };
        assert!(error.message.contains("parked until unix_ms 1777000000000"));
        assert!(error.message.contains("overnight CI"));
        assert!(error.message.contains("message was not queued"));
    }

    #[tokio::test]
    async fn set_config_soft_limit_updates_live_and_meter_then_gate_denies() {
        let sessions = Sessions::new();
        let (log, live) = insert_live_session(&sessions, "s1", Capability::root());
        // Seed a resolved snapshot so the hard limit (and mu-a79g output
        // budget) are known — the latter must survive the set_config
        // soft-limit change below (carry-forward, no route catalog here).
        log.append(
            EventActor::System,
            EventPayload::SessionConfigResolved {
                context_soft_limit: 200_000,
                context_hard_limit: Some(1_000_000),
                max_output_tokens: Some(32_000),
            },
        );
        live.store(200_000, Ordering::Relaxed);

        // get returns ONLY the requested keys.
        let resp = handle_get_config(
            cfg_req(
                GetConfigRequest::METHOD,
                json!({"session_id": "s1", "keys": ["context.soft_limit", "context.hard_limit"]}),
            ),
            sessions.clone(),
        )
        .await;
        let v = serde_json::to_value(&resp).unwrap();
        assert_eq!(v["result"]["values"]["context.soft_limit"], json!(200_000));
        assert_eq!(
            v["result"]["values"]["context.hard_limit"],
            json!(1_000_000)
        );
        assert!(
            v["result"]["values"].get("context.used_tokens").is_none(),
            "an unrequested key must never appear in the response"
        );

        // set soft limit → applied; live cell AND the meter (event) update.
        let resp = handle_set_config(
            cfg_req(
                SetConfigRequest::METHOD,
                json!({"session_id": "s1", "entries": [{"key": "context.soft_limit", "value": 120_000}]}),
            ),
            sessions.clone(),
        )
        .await;
        let v = serde_json::to_value(&resp).unwrap();
        assert_eq!(
            v["result"]["applied"][0]["key"],
            json!("context.soft_limit")
        );
        assert!(v["result"]["rejected"].as_array().unwrap().is_empty());
        assert_eq!(live.load(Ordering::Relaxed), 120_000);
        // mu-a79g: soft limit updated, hard limit + output budget carried
        // forward from the seeded snapshot (set_config has no catalog).
        assert_eq!(
            log.context_limits(),
            Some((120_000, Some(1_000_000), Some(32_000)))
        );

        // read-only key + unknown key are both rejected (others still apply).
        let resp = handle_set_config(
            cfg_req(
                SetConfigRequest::METHOD,
                json!({"session_id": "s1", "entries": [
                    {"key": "context.hard_limit", "value": 5},
                    {"key": "nope.key", "value": 1}
                ]}),
            ),
            sessions.clone(),
        )
        .await;
        let v = serde_json::to_value(&resp).unwrap();
        assert_eq!(v["result"]["rejected"].as_array().unwrap().len(), 2);

        // capability gate: downgrade to ReadOnly → set denied, value unchanged.
        if let Some(c) = sessions.capability("s1") {
            c.lock().unwrap().config = ConfigCapability::ReadOnly;
        }
        let resp = handle_set_config(
            cfg_req(
                SetConfigRequest::METHOD,
                json!({"session_id": "s1", "entries": [{"key": "context.soft_limit", "value": 99_000}]}),
            ),
            sessions.clone(),
        )
        .await;
        let v = serde_json::to_value(&resp).unwrap();
        assert!(
            v["error"].is_object(),
            "set_config must be denied when config capability is ReadOnly"
        );
        assert_eq!(
            live.load(Ordering::Relaxed),
            120_000,
            "a denied set must not change the live value"
        );
        // ReadOnly can still read.
        let resp = handle_get_config(
            cfg_req(
                GetConfigRequest::METHOD,
                json!({"session_id": "s1", "keys": ["context.soft_limit"]}),
            ),
            sessions.clone(),
        )
        .await;
        let v = serde_json::to_value(&resp).unwrap();
        assert_eq!(v["result"]["values"]["context.soft_limit"], json!(120_000));
    }

    /// mu-0x5i: the `index.*` capability-hint knobs are addressable
    /// through the SAME generic key→value messages as `context.*` — the
    /// operator's requirement was one `/config <key>=<value>` surface,
    /// not a bespoke command per knob. Writes must reach the cell the
    /// running agent loop reads, so tuning costs no restart.
    #[tokio::test]
    async fn set_config_tunes_capability_hints_live() {
        let sessions = Sessions::new();
        let hints = Arc::new(LiveHintConfig::new(false, 3, 0.5, false));
        let _ = insert_live_session_with_hints(
            &sessions,
            "s1",
            Capability::root(),
            Some(hints.clone()),
        );

        // Enable + retune in one request, mixing types (and a string
        // "true", which is what a naive frontend sends).
        let resp = handle_set_config(
            cfg_req(
                SetConfigRequest::METHOD,
                json!({"session_id": "s1", "entries": [
                    {"key": "index.discover_injection", "value": "true"},
                    {"key": "index.discover_injection_limit", "value": 5},
                    {"key": "index.discover_injection_min_score_ratio", "value": 0.75}
                ]}),
            ),
            sessions.clone(),
        )
        .await;
        let v = serde_json::to_value(&resp).unwrap();
        assert_eq!(v["result"]["applied"].as_array().unwrap().len(), 3);
        assert!(v["result"]["rejected"].as_array().unwrap().is_empty());
        // The live cell the loop reads — not a copy.
        assert!(hints.enabled());
        assert_eq!(hints.limit(), 5);
        assert_eq!(hints.min_score_ratio(), 0.75);

        // A ratio outside 0..=1 is REJECTED, not clamped: "50" meaning
        // "50%" must not silently become 1.0 and look like it worked.
        let resp = handle_set_config(
            cfg_req(
                SetConfigRequest::METHOD,
                json!({"session_id": "s1", "entries": [
                    {"key": "index.discover_injection_min_score_ratio", "value": 50}
                ]}),
            ),
            sessions.clone(),
        )
        .await;
        let v = serde_json::to_value(&resp).unwrap();
        assert_eq!(v["result"]["rejected"].as_array().unwrap().len(), 1);
        assert_eq!(
            hints.min_score_ratio(),
            0.75,
            "a rejected write must not move the live value"
        );

        // `"*"` reports the index keys alongside the context ones, so
        // `/config get all` can actually interrogate the whole surface.
        let resp = handle_get_config(
            cfg_req(
                GetConfigRequest::METHOD,
                json!({"session_id": "s1", "keys": ["*"]}),
            ),
            sessions.clone(),
        )
        .await;
        let v = serde_json::to_value(&resp).unwrap();
        assert_eq!(
            v["result"]["values"]["index.discover_injection"],
            json!(true)
        );
        assert_eq!(
            v["result"]["values"]["index.discover_injection_limit"],
            json!(5)
        );
        assert_eq!(
            v["result"]["values"]["index.discover_injection_min_score_ratio"],
            json!(0.75)
        );
        assert_eq!(
            v["result"]["values"]["index.discover_injection_semantic"],
            json!(false)
        );
    }

    /// A `--bare` session is never wired for injection, so the keys read
    /// Null and writing them is rejected with a reason rather than
    /// silently pretending to work.
    #[tokio::test]
    async fn capability_hint_keys_are_inert_on_a_bare_session() {
        let sessions = Sessions::new();
        let _ = insert_live_session_with_hints(&sessions, "s1", Capability::root(), None);

        let resp = handle_get_config(
            cfg_req(
                GetConfigRequest::METHOD,
                json!({"session_id": "s1", "keys": ["index.discover_injection"]}),
            ),
            sessions.clone(),
        )
        .await;
        let v = serde_json::to_value(&resp).unwrap();
        assert_eq!(
            v["result"]["values"]["index.discover_injection"],
            json!(null),
            "asked-and-nothing is a different fact from no-such-key"
        );

        let resp = handle_set_config(
            cfg_req(
                SetConfigRequest::METHOD,
                json!({"session_id": "s1", "entries": [
                    {"key": "index.discover_injection", "value": true}
                ]}),
            ),
            sessions.clone(),
        )
        .await;
        let v = serde_json::to_value(&resp).unwrap();
        assert_eq!(v["result"]["rejected"].as_array().unwrap().len(), 1);
        assert!(v["result"]["applied"].as_array().unwrap().is_empty());
    }

    // mu-8bkf: compaction policy resolution from config.  Pins that
    // all named policies resolve to Some (hash-and-summary now wires the
    // real policy or canned judge fallback) and that unknown/explicit-none
    // values still resolve to None.
    #[test]
    fn compaction_policy_resolves_per_config_value() {
        use mu_core::config::CompactionConfig;
        use mu_core::context::compaction::hash_summary::DEFAULT_POLICY_ID;
        let cfg = |p: &str| CompactionConfig {
            default_policy: p.to_string(),
            context_soft_limit: Some(150_000),
            ..Default::default()
        };
        // Heuristic resolves to Some(SpanFamilyDropPolicy).
        assert!(resolve_compaction_policy(&cfg("heuristic")).is_some());

        // hash-and-summary now wires the real policy (with canned judge
        // fallback when ranking is empty, as in the default config).
        let hns = resolve_compaction_policy(&cfg("hash-and-summary"));
        assert!(hns.is_some(), "hash-and-summary must resolve to Some");
        let hns = resolve_compaction_policy(&cfg("hash_summary"));
        assert!(hns.is_some(), "hash_summary alias must resolve to Some");
        // Policy label should match HashAndSummaryPolicy's DEFAULT_POLICY_ID.
        assert_eq!(
            resolve_compaction_policy(&cfg("hash-and-summary"))
                .unwrap()
                .policy_label(),
            DEFAULT_POLICY_ID,
            "hash-and-summary policy_label must be DEFAULT_POLICY_ID"
        );

        // Explicit no-op and unknown resolve to None.
        assert!(resolve_compaction_policy(&cfg("no-compaction")).is_none());
        assert!(resolve_compaction_policy(&cfg("none")).is_none());
        assert!(resolve_compaction_policy(&cfg("")).is_none());
        assert!(resolve_compaction_policy(&cfg("bogus")).is_none());
    }

    // mu-8bkf judge round: a NON-EMPTY ranking where no entry is
    // constructible is configured-intent-failed and must degrade to the
    // heuristic span-family drop — not the canned bench judge, which is
    // reserved for the deliberate zero-config (empty-ranking) path.
    #[test]
    fn all_unavailable_ranking_falls_back_to_heuristic_not_canned() {
        use mu_core::config::{CompactionConfig, CompactionJudgeConfig, JudgeRankingEntry};
        use mu_core::context::compaction::hash_summary::DEFAULT_POLICY_ID;

        let cfg = CompactionConfig {
            default_policy: "hash-and-summary".to_string(),
            context_soft_limit: Some(150_000),
            judge: CompactionJudgeConfig {
                ranking: vec![JudgeRankingEntry {
                    provider: "not-a-real-provider".to_string(),
                    model: "irrelevant".to_string(),
                    auth: "api_key".to_string(),
                }],
                ..Default::default()
            },
        };
        let policy = resolve_compaction_policy(&cfg)
            .expect("hash-and-summary with failed ranking must still resolve to Some");
        assert_eq!(
            policy.policy_label(),
            "span-family-drop",
            "configured-but-unconstructible ranking must degrade to heuristic"
        );

        // Contrast: the deliberate empty-ranking path stays hash-and-summary.
        let zero_config = CompactionConfig {
            default_policy: "hash-and-summary".to_string(),
            context_soft_limit: Some(150_000),
            ..Default::default()
        };
        assert_eq!(
            resolve_compaction_policy(&zero_config)
                .unwrap()
                .policy_label(),
            DEFAULT_POLICY_ID,
            "empty ranking keeps the canned-judge hash-and-summary path"
        );
    }

    // mu-8bkf: ranking_entry_to_selector maps known provider strings
    // to the correct ProviderSelector variants (including aliases), and
    // returns None for unsupported provider strings.
    #[test]
    fn ranking_entry_to_selector_maps_known_providers() {
        use mu_core::config::JudgeRankingEntry;
        use mu_core::protocol::ProviderSelector;

        let entry = |p: &str, m: &str| JudgeRankingEntry {
            provider: p.to_string(),
            model: m.to_string(),
            auth: "api_key".to_string(),
        };

        // anthropic aliases
        let sel = ranking_entry_to_selector(&entry("anthropic", "claude-haiku-4-5"));
        assert!(
            matches!(sel, Some(ProviderSelector::AnthropicApi { model }) if model == "claude-haiku-4-5"),
            "anthropic → AnthropicApi"
        );
        let sel = ranking_entry_to_selector(&entry("anthropic_api", "haiku"));
        assert!(
            matches!(sel, Some(ProviderSelector::AnthropicApi { .. })),
            "anthropic_api → AnthropicApi"
        );
        let sel = ranking_entry_to_selector(&entry("anthropic-api", "haiku"));
        assert!(
            matches!(sel, Some(ProviderSelector::AnthropicApi { .. })),
            "anthropic-api → AnthropicApi"
        );

        // openrouter
        let sel = ranking_entry_to_selector(&entry("openrouter", "anthropic/claude-haiku-4.5"));
        assert!(
            matches!(sel, Some(ProviderSelector::Openrouter { .. })),
            "openrouter → Openrouter"
        );

        // codex aliases
        let sel = ranking_entry_to_selector(&entry("openai_codex", "gpt-4o"));
        assert!(
            matches!(sel, Some(ProviderSelector::OpenaiCodex { .. })),
            "openai_codex → OpenaiCodex"
        );
        let sel = ranking_entry_to_selector(&entry("codex", "gpt-4o"));
        assert!(
            matches!(sel, Some(ProviderSelector::OpenaiCodex { .. })),
            "codex → OpenaiCodex"
        );

        // ollama
        let sel = ranking_entry_to_selector(&entry("ollama", "qwen3"));
        assert!(
            matches!(sel, Some(ProviderSelector::Ollama { .. })),
            "ollama → Ollama"
        );

        // unknown → None
        assert!(
            ranking_entry_to_selector(&entry("magic-ai", "model")).is_none(),
            "unknown provider → None"
        );
    }

    /// Exercise the real create -> assemble -> provider schema path, not the
    /// CLI parser. Mesh transport is represented at its injection seam by
    /// inert who/dm tools: this must not require or contact a shared NATS bus.
    #[tokio::test]
    async fn explicit_empty_tools_final_schema_with_durable_events_and_mesh() {
        use mu_core::agent::{MessageInput, Provider, ProviderError, ProviderEvent, ToolSpec};

        struct SchemaProbe(tokio::sync::mpsc::UnboundedSender<Vec<String>>);
        #[async_trait::async_trait]
        impl Provider for SchemaProbe {
            async fn stream(
                &self,
                system: Option<&str>,
                effort: Option<&str>,
                input: MessageInput<'_>,
                tools: &[ToolSpec],
                cancel: tokio::sync::oneshot::Receiver<()>,
            ) -> Result<futures::stream::BoxStream<'static, ProviderEvent>, ProviderError>
            {
                self.0
                    .send(tools.iter().map(|t| t.name.clone()).collect())
                    .unwrap();
                mu_ai::FauxProvider::echo()
                    .stream(system, effort, input, tools, cancel)
                    .await
            }
        }
        struct MeshTool(&'static str);
        #[async_trait::async_trait]
        impl Tool for MeshTool {
            fn spec(&self) -> ToolSpec {
                ToolSpec {
                    name: self.0.into(),
                    ..ToolSpec::default()
                }
            }
            async fn execute(
                &self,
                _: Value,
                _: tokio::sync::oneshot::Receiver<()>,
            ) -> mu_core::agent::ToolResult {
                panic!("schema test must not execute mesh tools")
            }
        }

        // An omitted request field and an explicit false preserve the normal
        // nonempty grant, including durable infrastructure and mesh tools.
        for tool_free in [None, Some(false), Some(true)] {
            let dir = tempfile::tempdir().unwrap();
            let mut config = mu_core::config::Config::default();
            config.recall.bare = true;
            config.recall.enabled = false;
            let di = DaemonInfo::new("empty-tools-test")
                .with_config(config)
                .with_events_dir(Some(dir.path().to_path_buf()));
            let daemon_id = di.daemon_id().to_string();
            let sessions = Sessions::new();
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let factory: ProviderFactory =
                Arc::new(move |_, _| Ok(Arc::new(SchemaProbe(tx.clone()))));
            let tools: Arc<Vec<Arc<dyn Tool>>> = Arc::new(vec![
                Arc::new(crate::tools::ReadTool::new()),
                Arc::new(MeshTool("who")),
                Arc::new(MeshTool("dm")),
            ]);
            let mut params = json!({"provider": {"kind": "anthropic_api", "model": "faux"}});
            if let Some(value) = tool_free {
                params["tool_free"] = json!(value);
            }
            let response = handle_create_session(
                cfg_req(CreateSessionRequest::METHOD, params),
                NotificationWriter::sink(),
                sessions.clone(),
                factory,
                tools,
                Arc::new(Vec::new()),
                di,
            );
            let value = serde_json::to_value(response).unwrap();
            let id = value["result"]["session_id"]
                .as_str()
                .unwrap_or_else(|| panic!("{value}"))
                .to_string();
            let response = handle_ask_session(
                cfg_req(
                    AskSessionRequest::METHOD,
                    json!({"session_id": id, "user_message": "hello"}),
                ),
                sessions.clone(),
                None,
            )
            .await;
            assert!(matches!(response, Response::Ok { .. }), "{response:?}");
            let names = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
                .await
                .unwrap()
                .unwrap();
            let cap = sessions.capability(&id).unwrap().lock().unwrap().clone();
            if tool_free == Some(true) {
                assert!(names.is_empty(), "provider saw tools: {names:?}");
                assert_eq!(cap.allowed_tools, Some(HashSet::new()));
                for name in ["read", "who", "dm", "spawn_worker", "mailbox", "discover"] {
                    assert_eq!(
                        cap.check_allow(name),
                        mu_core::capability::CapabilityCheck::DeniedToolNotAllowed
                    );
                }
            } else {
                for name in ["read", "who", "dm", "spawn_worker", "mailbox", "discover"] {
                    assert!(names.iter().any(|n| n == name), "missing {name}: {names:?}");
                }
            }
            let path = dir.path().join(&daemon_id).join(format!("{id}.jsonl"));
            assert!(
                std::fs::read_to_string(&path)
                    .unwrap()
                    .contains("session_created"),
                "durable session log: {path:?}"
            );
            sessions.remove_with_teardown(&id).await;
        }
    }

    #[test]
    fn root_launch_capability_names_final_session_tools() {
        use crate::tools::{GrepTool, ReadTool};
        use mu_core::capability::Capability;

        let base: Vec<Arc<dyn Tool>> = vec![
            Arc::new(ReadTool::new()),
            Arc::new(GrepTool::new()),
            // mu-spk7: watch rides bash's grant — bash must be in the base
            // set for watch to appear in the launch capability.
            Arc::new(crate::tools::BashTool::new(
                crate::tools::BashMode::strict_with_extras(&[], false),
            )),
        ];
        let sessions = Sessions::new();
        let di = DaemonInfo::new("test")
            .with_events_dir(Some(std::path::PathBuf::from("/tmp/mu-test-events")));
        let mut tools = session_spawn_tools(
            &base,
            &sessions,
            &di,
            "session-42",
            &mu_core::capability::AutonomyCapability::Disallowed,
        );
        let capability = Arc::new(Mutex::new(Capability::root()));
        let discover_siblings = Arc::new(tools.clone());
        tools.push(Arc::new(crate::tools::DiscoverTool::new(
            discover_siblings,
            Arc::new(Vec::new()),
            capability.clone(),
            false,
        )));

        apply_root_launch_tool_capability(&capability, &tools);

        let cap = capability.lock().expect("capability lock");
        let allowed = cap.allowed_tools.as_ref().expect("allowed_tools set");
        for expected in ["read", "grep", "bash", "spawn_worker", "watch", "discover"] {
            assert!(
                allowed.contains(expected),
                "root launch capability should include {expected}; got {allowed:?}"
            );
        }
        assert!(
            !allowed.contains("write"),
            "root launch capability must not invent tools absent from the session"
        );
    }

    // mu-slat: per-session injection of the spawn_worker tool. In
    // production every session gets one scoped to its own id (so worker
    // results wake the caller); in tests/ephemeral mode (no events_dir)
    // it must be absent.
    #[test]
    fn session_spawn_tools_injects_spawn_worker_in_production() {
        let base: Vec<Arc<dyn Tool>> = vec![];
        let sessions = Sessions::new();
        let di = DaemonInfo::new("test")
            .with_events_dir(Some(std::path::PathBuf::from("/tmp/mu-test-events")));
        let tools = session_spawn_tools(
            &base,
            &sessions,
            &di,
            "session-42",
            &mu_core::capability::AutonomyCapability::Disallowed,
        );
        assert!(
            tools.iter().any(|t| t.spec().name == "spawn_worker"),
            "production session should get a spawn_worker tool",
        );
    }

    // mu-watch-tool-wakeup-o03p: the watch tool is injected per-session
    // alongside spawn_worker (production only), scoped to the session id
    // so a finished watch wakes the caller.
    #[test]
    fn session_spawn_tools_injects_watch_in_production() {
        // mu-spk7: watch rides bash's grant — the base set must include
        // bash for watch to be injected.
        let base: Vec<Arc<dyn Tool>> = vec![Arc::new(crate::tools::BashTool::new(
            crate::tools::BashMode::strict_with_extras(&[], false),
        ))];
        let sessions = Sessions::new();
        let di = DaemonInfo::new("test")
            .with_events_dir(Some(std::path::PathBuf::from("/tmp/mu-test-events")));
        let tools = session_spawn_tools(
            &base,
            &sessions,
            &di,
            "session-42",
            &mu_core::capability::AutonomyCapability::Disallowed,
        );
        assert!(
            tools.iter().any(|t| t.spec().name == "watch"),
            "production session with bash granted should get a watch tool",
        );
    }

    #[test]
    fn session_spawn_tools_omits_watch_without_bash_grant() {
        // mu-spk7 (operator ruling): watch is command execution, so a
        // session launched WITHOUT bash gets no watch either — otherwise
        // allowlisted commands remain reachable through the back door
        // (observed: a bare `mu ask` session reading files via
        // watch("cat ...") after its read/bash calls were refused).
        let base: Vec<Arc<dyn Tool>> = vec![];
        let sessions = Sessions::new();
        let di = DaemonInfo::new("test")
            .with_events_dir(Some(std::path::PathBuf::from("/tmp/mu-test-events")));
        let tools = session_spawn_tools(
            &base,
            &sessions,
            &di,
            "session-42",
            &mu_core::capability::AutonomyCapability::Disallowed,
        );
        assert!(
            !tools.iter().any(|t| t.spec().name == "watch"),
            "no bash in the launch grant => no watch tool",
        );
    }

    #[test]
    fn session_spawn_tools_omits_watch_without_events_dir() {
        let base: Vec<Arc<dyn Tool>> = vec![];
        let sessions = Sessions::new();
        let di = DaemonInfo::new("test"); // no events_dir (tests / ephemeral)
        let tools = session_spawn_tools(
            &base,
            &sessions,
            &di,
            "session-42",
            &mu_core::capability::AutonomyCapability::Disallowed,
        );
        assert!(
            !tools.iter().any(|t| t.spec().name == "watch"),
            "no events_dir => no watch tool",
        );
    }

    #[test]
    fn session_spawn_tools_omits_spawn_worker_without_events_dir() {
        let base: Vec<Arc<dyn Tool>> = vec![];
        let sessions = Sessions::new();
        let di = DaemonInfo::new("test"); // no events_dir (tests / ephemeral)
        let tools = session_spawn_tools(
            &base,
            &sessions,
            &di,
            "session-42",
            &mu_core::capability::AutonomyCapability::Disallowed,
        );
        assert!(
            !tools.iter().any(|t| t.spec().name == "spawn_worker"),
            "no events_dir => no spawn_worker tool",
        );
    }

    // mu-7e21: autonomy tools are capability-gated, independent of
    // events_dir — the tool list must be honest in both directions.
    #[test]
    fn session_spawn_tools_injects_autonomy_tools_when_granted() {
        use mu_core::capability::AutonomyCapability;
        let base: Vec<Arc<dyn Tool>> = vec![];
        let sessions = Sessions::new();
        let di = DaemonInfo::new("test"); // no events_dir — gate is capability, not pots
        let granted = AutonomyCapability::Allowed {
            max_iterations: 10,
            max_wall_clock_ms: 60_000,
            max_total_tool_calls_in_autonomy: 100,
            allow_schedule_wakeup: true,
            allow_delegate_grader: false,
        };
        let tools = session_spawn_tools(&base, &sessions, &di, "session-42", &granted);
        assert!(
            tools.iter().any(|t| t.spec().name == "start_autonomous"),
            "autonomy grant => start_autonomous tool present",
        );
        assert!(
            tools.iter().any(|t| t.spec().name == "schedule_wakeup"),
            "allow_schedule_wakeup => schedule_wakeup tool present",
        );
    }

    #[test]
    fn session_spawn_tools_omits_schedule_wakeup_when_not_allowed() {
        use mu_core::capability::AutonomyCapability;
        let base: Vec<Arc<dyn Tool>> = vec![];
        let sessions = Sessions::new();
        let di = DaemonInfo::new("test");
        let granted = AutonomyCapability::Allowed {
            max_iterations: 10,
            max_wall_clock_ms: 60_000,
            max_total_tool_calls_in_autonomy: 100,
            allow_schedule_wakeup: false,
            allow_delegate_grader: false,
        };
        let tools = session_spawn_tools(&base, &sessions, &di, "session-42", &granted);
        assert!(
            tools.iter().any(|t| t.spec().name == "start_autonomous"),
            "autonomy grant => start_autonomous tool present",
        );
        assert!(
            !tools.iter().any(|t| t.spec().name == "schedule_wakeup"),
            "allow_schedule_wakeup: false => no schedule_wakeup tool",
        );
    }

    #[test]
    fn session_spawn_tools_omits_autonomy_tools_when_disallowed() {
        use mu_core::capability::AutonomyCapability;
        let base: Vec<Arc<dyn Tool>> = vec![];
        let sessions = Sessions::new();
        let di = DaemonInfo::new("test")
            .with_events_dir(Some(std::path::PathBuf::from("/tmp/mu-test-events")));
        let tools = session_spawn_tools(
            &base,
            &sessions,
            &di,
            "session-42",
            &AutonomyCapability::Disallowed,
        );
        assert!(
            !tools
                .iter()
                .any(|t| t.spec().name == "start_autonomous" || t.spec().name == "schedule_wakeup"),
            "INV-1: no autonomy grant => no autonomy tools, even in production",
        );
    }

    fn rehydrated_session_with_events(session_id: &str) -> Sessions {
        let sessions = Sessions::new();
        let log = SessionEventLog::new(session_id.to_string());
        log.append(
            EventActor::System,
            EventPayload::SessionCreated {
                provider_kind: "anthropic_api".into(),
                model: "haiku".into(),
                parent_session_id: None,
                branched_at_parent_event_id: None,
                usage_semantics: None,
            },
        );
        log.append(
            EventActor::User,
            EventPayload::UserMessage {
                content: "hello".into(),
            },
        );
        log.append(
            EventActor::System,
            EventPayload::Done {
                stop_reason: mu_core::agent::StopReason::EndTurn,
                usage: None,
                turn_count: 1,
                elapsed_ms: Some(42),
            },
        );
        sessions.insert_rehydrated(session_id.to_string(), Arc::new(log), None);
        sessions
    }

    #[test]
    fn session_stats_works_for_rehydrated_session() {
        let session_id = "ghost-stats";
        let sessions = rehydrated_session_with_events(session_id);

        let req = Request {
            jsonrpc: JSONRPC_VERSION.into(),
            id: json!(1),
            method: "session.stats".into(),
            params: json!({ "session_id": session_id }),
        };
        let resp = handle_session_stats(req, sessions);
        let value = serde_json::to_value(resp).expect("serialize response");
        let result = value
            .get("result")
            .expect("response must have a result, not an error");
        assert_eq!(result["session_id"], session_id);
        assert_eq!(result["provider_kind"], "anthropic_api");
        assert_eq!(result["model"], "haiku");
        assert_eq!(result["event_count"], 3);
        assert_eq!(result["ask_count"], 1);
        assert_eq!(result["elapsed_total_ms"], 42);
    }

    #[test]
    fn session_events_works_for_rehydrated_session() {
        let session_id = "ghost-events";
        let sessions = rehydrated_session_with_events(session_id);

        let req = Request {
            jsonrpc: JSONRPC_VERSION.into(),
            id: json!(2),
            method: "session.events".into(),
            params: json!({ "session_id": session_id }),
        };
        let resp = handle_session_events(req, sessions);
        let value = serde_json::to_value(resp).expect("serialize response");
        let result = value
            .get("result")
            .expect("response must have a result, not an error");
        let events = result["events"].as_array().expect("events array");
        assert_eq!(events.len(), 3);
        assert_eq!(events[0]["payload"]["kind"], "session_created");
        assert_eq!(events[2]["payload"]["kind"], "done");
        assert_eq!(result["end_of_log"], true);
    }

    /// A session whose log holds `n` user messages, ids 1..=n.
    fn session_with_messages(session_id: &str, n: usize) -> Sessions {
        let sessions = Sessions::new();
        let log = SessionEventLog::new(session_id.to_string());
        for i in 1..=n {
            log.append(
                EventActor::User,
                EventPayload::UserMessage {
                    content: format!("m{i}"),
                },
            );
        }
        sessions.insert_rehydrated(session_id.to_string(), Arc::new(log), None);
        sessions
    }

    fn events_page(sessions: Sessions, params: Value) -> Value {
        let req = Request {
            jsonrpc: JSONRPC_VERSION.into(),
            id: json!(1),
            method: "session.events".into(),
            params,
        };
        serde_json::to_value(handle_session_events(req, sessions)).expect("serialize response")
    }

    fn page_ids(result: &Value) -> Vec<u64> {
        result["events"]
            .as_array()
            .expect("events array")
            .iter()
            .map(|e| e["id"].as_u64().expect("event id"))
            .collect()
    }

    fn approvals_list(sessions: &Sessions, di: &DaemonInfo, params: Value) -> Value {
        let req = Request {
            jsonrpc: JSONRPC_VERSION.into(),
            id: json!(1),
            method: SessionApprovalsListRequest::METHOD.into(),
            params,
        };
        serde_json::to_value(handle_session_approvals_list(req, sessions.clone(), di))
            .expect("serialize response")
    }

    /// mu-051 P8c: session.approvals.list returns the prompts the gate is
    /// waiting on, oldest first, with when each is denied; not a settled
    /// one, not one whose line is not written yet; narrowed to one session
    /// on request, and an unknown session is an error.
    #[tokio::test]
    async fn session_approvals_list_returns_the_open_prompts() {
        use crate::serve::registry::tests::{insert_live, raise_prompt};
        let sessions = Sessions::new();
        let di = DaemonInfo::new("test");
        insert_live(&sessions, "s-a");
        insert_live(&sessions, "s-b");
        let first = raise_prompt(&sessions, "s-a", "req-1", Some(1_700_000_030_000));
        // Settled: logged and dropped by the gate.
        raise_prompt(&sessions, "s-b", "req-done", None);
        assert!(sessions.take_pending_approval("s-b", "req-done").is_some());
        // Raised later and waits. (Equal timestamps order by session id.)
        raise_prompt(&sessions, "s-b", "req-2", None);
        // Registered by the gate, line not yet written.
        let (tx, _rx) = tokio::sync::oneshot::channel();
        assert!(sessions.register_pending_approval_for_test("s-a", "req-unlogged", tx));

        let v = approvals_list(&sessions, &di, json!({}));
        let list = v["result"]["approvals"].as_array().expect("approvals");
        let ids: Vec<&str> = list
            .iter()
            .map(|a| a["request_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["req-1", "req-2"]);
        assert_eq!(list[0]["session_id"], "s-a");
        assert_eq!(list[0]["daemon_id"], di.daemon_id());
        assert_eq!(list[0]["tool_name"], "bash");
        assert_eq!(list[0]["raised_at_ms"], first);
        assert_eq!(list[0]["expires_at_ms"], 1_700_000_030_000_u64);
        assert!(list[1].get("expires_at_ms").is_none(), "waits: no deadline");

        let v = approvals_list(&sessions, &di, json!({ "session_id": "s-b" }));
        let list = v["result"]["approvals"].as_array().expect("approvals");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0]["request_id"], "req-2");

        let v = approvals_list(&sessions, &di, json!({ "session_id": "nope" }));
        assert_eq!(v["error"]["code"], codes::INVALID_PARAMS);
    }

    /// session.join answers with the from_end page, the cursor to page
    /// further back, where the stream takes over, and the session's state.
    #[test]
    fn session_join_returns_the_newest_page_and_the_state() {
        let sid = "joiner";
        let sessions = session_with_messages(sid, 10);
        let di = DaemonInfo::new("test");
        let req = Request {
            jsonrpc: JSONRPC_VERSION.into(),
            id: json!(1),
            method: SessionJoinRequest::METHOD.into(),
            params: json!({ "session_id": sid, "limit": 4 }),
        };
        let v = serde_json::to_value(handle_session_join(req, sessions.clone(), &di))
            .expect("serialize response");
        let r = &v["result"];
        assert_eq!(page_ids(r), vec![7, 8, 9, 10]);
        assert_eq!(r["prev_event_id"], 7);
        assert_eq!(r["last_event_id"], 10);
        assert_eq!(r["session"]["session_id"], sid);
        assert_eq!(r["session"]["daemon_id"], di.daemon_id());
        assert_eq!(r["session"]["is_remote"], false);

        // The page is the same one session.events from_end gives.
        let e = events_page(
            sessions.clone(),
            json!({ "session_id": sid, "from_end": true, "limit": 4 }),
        );
        assert_eq!(r["events"], e["result"]["events"]);

        // A short log fits in one page: nothing older to ask for.
        let req = Request {
            jsonrpc: JSONRPC_VERSION.into(),
            id: json!(2),
            method: SessionJoinRequest::METHOD.into(),
            params: json!({ "session_id": sid }),
        };
        let v = serde_json::to_value(handle_session_join(req, sessions.clone(), &di))
            .expect("serialize response");
        assert_eq!(page_ids(&v["result"]).len(), 10);
        assert!(v["result"].get("prev_event_id").is_none());

        // 0 is the default page size, not a page of one.
        let req = Request {
            jsonrpc: JSONRPC_VERSION.into(),
            id: json!(4),
            method: SessionJoinRequest::METHOD.into(),
            params: json!({ "session_id": sid, "limit": 0 }),
        };
        let v = serde_json::to_value(handle_session_join(req, sessions.clone(), &di))
            .expect("serialize response");
        assert_eq!(page_ids(&v["result"]).len(), 10);

        let req = Request {
            jsonrpc: JSONRPC_VERSION.into(),
            id: json!(3),
            method: SessionJoinRequest::METHOD.into(),
            params: json!({ "session_id": "nope" }),
        };
        let v = serde_json::to_value(handle_session_join(req, sessions, &di))
            .expect("serialize response");
        assert_eq!(v["error"]["code"], codes::INVALID_PARAMS);
    }

    /// from_end reads the newest page first; before_event_id walks back
    /// page by page, each page ascending, until prev_event_id runs out.
    #[test]
    fn session_events_pages_back_from_the_end() {
        let sid = "pager";
        let sessions = session_with_messages(sid, 10);

        let v = events_page(
            sessions.clone(),
            json!({ "session_id": sid, "from_end": true, "limit": 4 }),
        );
        let r = &v["result"];
        assert_eq!(page_ids(r), vec![7, 8, 9, 10]);
        assert_eq!(r["prev_event_id"], 7);
        assert_eq!(r["end_of_log"], true);
        assert!(r.get("next_event_id").is_none());

        let v = events_page(
            sessions.clone(),
            json!({ "session_id": sid, "before_event_id": 7, "limit": 4 }),
        );
        let r = &v["result"];
        assert_eq!(page_ids(r), vec![3, 4, 5, 6]);
        assert_eq!(r["prev_event_id"], 3);
        assert_eq!(r["end_of_log"], false, "7..=10 are newer than this page");
        assert_eq!(r["next_event_id"], 6);

        let v = events_page(
            sessions,
            json!({ "session_id": sid, "before_event_id": 3, "limit": 4 }),
        );
        let r = &v["result"];
        assert_eq!(page_ids(r), vec![1, 2]);
        assert!(r.get("prev_event_id").is_none(), "nothing older than id 1");
    }

    /// after_event_id stays a lower bound on a backward page, and the
    /// kinds filter applies before the page is cut.
    #[test]
    fn session_events_backward_respects_after_and_kinds() {
        let sid = "pager-bounds";
        let sessions = session_with_messages(sid, 10);

        let v = events_page(
            sessions.clone(),
            json!({ "session_id": sid, "after_event_id": 5, "before_event_id": 9, "limit": 10 }),
        );
        assert_eq!(page_ids(&v["result"]), vec![6, 7, 8]);
        assert!(v["result"].get("prev_event_id").is_none());

        let v = events_page(
            sessions,
            json!({ "session_id": sid, "from_end": true, "kinds_filter": ["done"] }),
        );
        let r = &v["result"];
        assert_eq!(page_ids(r), Vec::<u64>::new());
        assert_eq!(r["end_of_log"], true);
        assert!(r.get("prev_event_id").is_none());
    }

    #[test]
    fn session_events_from_end_and_before_are_exclusive() {
        let sid = "pager-both";
        let sessions = session_with_messages(sid, 3);
        let v = events_page(
            sessions,
            json!({ "session_id": sid, "from_end": true, "before_event_id": 2 }),
        );
        assert!(v.get("result").is_none(), "{v}");
        assert_eq!(v["error"]["code"], codes::INVALID_PARAMS);
    }

    // ---- mu-59hmw: operator-supplied grants at session creation ----

    fn grants_of(sessions: &Sessions, id: &str) -> std::collections::HashSet<String> {
        let cap = sessions.capability(id).expect("live capability handle");
        let cap = cap.lock().expect("capability lock");
        cap.grants.iter().map(|g| g.name.clone()).collect()
    }

    /// The grants a create call names are what the session's capability
    /// holds — and a session created without any holds none.
    #[tokio::test]
    async fn create_session_grants_land_on_the_capability() {
        let sessions = Sessions::new();
        let value = create_faux_session(
            DaemonInfo::new("test"),
            &sessions,
            json!({
                "provider": { "kind": "anthropic_api", "model": "faux" },
                "grants": [{ "name": "infra.env.apply" }, { "name": "infra.scout.readonly" }],
            }),
        );
        let id = value["result"]["session_id"]
            .as_str()
            .unwrap_or_else(|| panic!("create must succeed, got {value}"))
            .to_string();
        let armed: Vec<_> = sessions
            .event_log(&id)
            .expect("log")
            .snapshot()
            .into_iter()
            .filter_map(|e| match e.payload {
                EventPayload::GrantsArmed { grants } => Some(grants),
                _ => None,
            })
            .collect();
        assert_eq!(
            armed,
            vec![vec![
                "infra.env.apply".to_string(),
                "infra.scout.readonly".to_string()
            ]],
            "the grants are on the log, once, sorted"
        );
        assert_eq!(
            grants_of(&sessions, &id),
            ["infra.env.apply", "infra.scout.readonly"]
                .into_iter()
                .map(String::from)
                .collect::<std::collections::HashSet<_>>()
        );

        let value = create_faux_session(
            DaemonInfo::new("test"),
            &sessions,
            json!({ "provider": { "kind": "anthropic_api", "model": "faux" } }),
        );
        let bare = value["result"]["session_id"].as_str().expect("created");
        assert!(
            grants_of(&sessions, bare).is_empty(),
            "root holds no grants"
        );
        assert!(
            !sessions
                .event_log(bare)
                .expect("log")
                .snapshot()
                .iter()
                .any(|e| matches!(e.payload, EventPayload::GrantsArmed { .. })),
            "no grants, no GrantsArmed record"
        );
    }

    /// mu-09z5y: a session that has bash records its exec context once at
    /// build; a session without bash records none.
    #[tokio::test]
    async fn create_session_records_exec_context_only_with_bash() {
        let exec_contexts = |sessions: &Sessions, id: &str| -> Vec<EventPayload> {
            sessions
                .event_log(id)
                .expect("log")
                .snapshot()
                .into_iter()
                .filter(|e| matches!(e.payload, EventPayload::ExecContext { .. }))
                .map(|e| e.payload)
                .collect()
        };
        let sessions = Sessions::new();
        let bash: Vec<Arc<dyn Tool>> = vec![Arc::new(crate::tools::BashTool::new(
            crate::tools::bash::BashMode::strict_with_extras(&[], false),
        ))];
        let resp = handle_create_session(
            Request {
                jsonrpc: JSONRPC_VERSION.into(),
                id: json!(1),
                method: "create_session".into(),
                params: json!({ "provider": { "kind": "anthropic_api", "model": "faux" } }),
            },
            mu_core::transport::NotificationWriter::sink(),
            sessions.clone(),
            crate::serve::factory::make_provider_factory(false, None, None),
            Arc::new(bash),
            Arc::new(Vec::new()),
            DaemonInfo::new("test"),
        );
        let value = serde_json::to_value(&resp).expect("serialize response");
        let with_bash = value["result"]["session_id"]
            .as_str()
            .unwrap_or_else(|| panic!("create must succeed, got {value}"))
            .to_string();
        let recorded = exec_contexts(&sessions, &with_bash);
        assert_eq!(recorded.len(), 1, "{recorded:?}");
        let EventPayload::ExecContext { bash_mode, env, .. } = &recorded[0] else {
            unreachable!()
        };
        // DaemonInfo::new's default bash settings: strict, no approval
        assert_eq!(bash_mode, "strict");
        for name in env.keys() {
            assert!(
                crate::tools::bash::ENV_WHITELIST.contains(&name.as_str()),
                "a strict child only receives the whitelist: {name}"
            );
        }

        let value = create_faux_session(
            DaemonInfo::new("test"),
            &sessions,
            json!({ "provider": { "kind": "anthropic_api", "model": "faux" } }),
        );
        let bare = value["result"]["session_id"].as_str().expect("created");
        assert!(
            exec_contexts(&sessions, bare).is_empty(),
            "no bash, no ExecContext"
        );

        // the daemon offers bash, but a tool_free session can't run it
        let bash: Vec<Arc<dyn Tool>> = vec![Arc::new(crate::tools::BashTool::new(
            crate::tools::bash::BashMode::strict_with_extras(&[], false),
        ))];
        let resp = handle_create_session(
            Request {
                jsonrpc: JSONRPC_VERSION.into(),
                id: json!(1),
                method: "create_session".into(),
                params: json!({
                    "provider": { "kind": "anthropic_api", "model": "faux" },
                    "tool_free": true,
                }),
            },
            mu_core::transport::NotificationWriter::sink(),
            sessions.clone(),
            crate::serve::factory::make_provider_factory(false, None, None),
            Arc::new(bash),
            Arc::new(Vec::new()),
            DaemonInfo::new("test"),
        );
        let value = serde_json::to_value(&resp).expect("serialize response");
        let tool_free = value["result"]["session_id"]
            .as_str()
            .unwrap_or_else(|| panic!("create must succeed, got {value}"))
            .to_string();
        assert!(
            exec_contexts(&sessions, &tool_free).is_empty(),
            "a tool_free session records no ExecContext even when the daemon offers bash"
        );
    }

    /// mu-09z5y: the exec-context gate follows the session's grant: bash or
    /// watch allowed (watch alone included) records, neither doesn't, and a
    /// daemon without bash never does.
    #[test]
    fn session_may_run_commands_follows_the_grant() {
        let with_bash: Vec<Arc<dyn Tool>> = vec![Arc::new(crate::tools::BashTool::new(
            crate::tools::bash::BashMode::Yolo,
        ))];
        let grant = |names: Option<&[&str]>| {
            let mut cap = Capability::root();
            cap.allowed_tools = names.map(|n| n.iter().map(|s| s.to_string()).collect());
            cap
        };
        for (names, want) in [
            (None, true),
            (Some(&["bash"][..]), true),
            (Some(&["watch"][..]), true),
            (Some(&["read", "watch"][..]), true),
            (Some(&["read", "grep"][..]), false),
            (Some(&[][..]), false),
        ] {
            assert_eq!(
                session_may_run_commands(&with_bash, &grant(names)),
                want,
                "{names:?}"
            );
        }
        assert!(
            !session_may_run_commands(&[], &grant(None)),
            "no bash on the daemon"
        );
    }

    /// Two entries for one grant name with different policies refuse the
    /// session: keeping either would guess which narrowing was meant.
    #[tokio::test]
    async fn create_session_conflicting_grants_refuse_the_session() {
        let sessions = Sessions::new();
        let value = create_faux_session(
            DaemonInfo::new("test"),
            &sessions,
            json!({
                "provider": { "kind": "anthropic_api", "model": "faux" },
                "grants": [
                    { "name": "infra.env.apply" },
                    { "name": "infra.env.apply", "policy": { "deny": "*" } },
                ],
            }),
        );
        assert_eq!(
            value["error"]["code"],
            json!(codes::INVALID_PARAMS),
            "{value}"
        );
        let msg = value["error"]["message"].as_str().expect("message");
        assert!(msg.contains("infra.env.apply"), "{msg}");
    }

    // ---- mu-048: arming the spend ceiling at session creation ----

    /// A catalog that prices the faux provider (`anthropic_api/faux`, the
    /// factory's sentinel), so a ceiling can arm on it; `priced` false
    /// leaves it unmeterable.
    fn spend_fixture_catalog(priced: bool) -> Arc<mu_core::model_catalog::ModelCatalogConfig> {
        let pricing = if priced {
            "[models.faux.pricing]\ninput_per_mtok = 1.0\noutput_per_mtok = 1.0\n"
        } else {
            ""
        };
        let toml = format!("[providers.anthropic_api]\nkind = \"anthropic_api\"\n[models.faux]\nmodel = \"faux\"\n{pricing}");
        Arc::new(toml::from_str(&toml).expect("fixture catalog"))
    }

    fn create_faux_session(
        di: DaemonInfo,
        sessions: &Sessions,
        params: serde_json::Value,
    ) -> serde_json::Value {
        let factory = crate::serve::factory::make_provider_factory(false, None, None);
        let resp = handle_create_session(
            Request {
                jsonrpc: JSONRPC_VERSION.into(),
                id: json!(1),
                method: "create_session".into(),
                params,
            },
            mu_core::transport::NotificationWriter::sink(),
            sessions.clone(),
            factory,
            Arc::new(Vec::new()),
            Arc::new(Vec::new()),
            di,
        );
        serde_json::to_value(&resp).expect("serialize response")
    }

    fn spend_armed_of(log: &SessionEventLog) -> Option<EventPayload> {
        log.snapshot().into_iter().find_map(|e| match e.payload {
            p @ EventPayload::SpendArmed { .. } => Some(p),
            _ => None,
        })
    }

    fn cost_carried_of(log: &SessionEventLog) -> Option<mu_core::pricing::SessionCost> {
        log.snapshot().into_iter().find_map(|e| match e.payload {
            EventPayload::CostCarried { session } => Some(session),
            _ => None,
        })
    }

    /// `[spend]` enabled in the daemon config arms every session it
    /// creates; the ceiling is on the log (`SpendArmed`, no carried
    /// figure for a fresh session) and the status reads it from there.
    #[tokio::test]
    async fn spend_config_default_arms_a_fresh_session_and_logs_it() {
        let mut config = mu_core::config::Config::default();
        config.spend.enabled = true;
        config.spend.max_usd = Some(2.0);
        let di = DaemonInfo::new("test")
            .with_config(config)
            .with_rate_cards(spend_fixture_catalog(true));
        let sessions = Sessions::new();
        let value = create_faux_session(
            di,
            &sessions,
            json!({ "provider": { "kind": "anthropic_api", "model": "faux" } }),
        );
        let id = value["result"]["session_id"]
            .as_str()
            .unwrap_or_else(|| panic!("create must succeed, got {value}"))
            .to_string();
        let log = sessions.event_log(&id).expect("log");
        let ceiling = log.spend_ceiling().expect("a ceiling on the log");
        assert_eq!(ceiling.max_usd(), 2.0);
        assert!(matches!(
            spend_armed_of(&log),
            Some(EventPayload::SpendArmed { .. })
        ));
    }

    /// A ceiling on a lane with no rate card refuses the session with the
    /// reason — never a silently unmetered run. So does a half-set
    /// `[spend]` (enabled, no `max_usd`).
    #[tokio::test]
    async fn spend_ceiling_on_an_unpriceable_lane_refuses_the_session() {
        let sessions = Sessions::new();
        let di = DaemonInfo::new("test").with_rate_cards(spend_fixture_catalog(false));
        let value = create_faux_session(
            di,
            &sessions,
            json!({
                "provider": { "kind": "anthropic_api", "model": "faux" },
                "spend_ceiling": { "max_usd": 1.0 },
            }),
        );
        let msg = value["error"]["message"]
            .as_str()
            .unwrap_or_else(|| panic!("create must be refused, got {value}"));
        assert!(msg.contains("no rate card"), "{msg}");

        let mut config = mu_core::config::Config::default();
        config.spend.enabled = true;
        let di = DaemonInfo::new("test")
            .with_config(config)
            .with_rate_cards(spend_fixture_catalog(true));
        let value = create_faux_session(
            di,
            &sessions,
            json!({ "provider": { "kind": "anthropic_api", "model": "faux" } }),
        );
        let msg = value["error"]["message"]
            .as_str()
            .unwrap_or_else(|| panic!("create must be refused, got {value}"));
        assert!(msg.contains("[spend]"), "{msg}");
    }

    /// A resumed head carries the predecessor's figure on its own log —
    /// ceiling or not — so the chain adds up and a later ceiling restores
    /// from all of it: the predecessor spent $1.00 at $1/MTok; an UNARMED
    /// head's cost projection opens at $1.00; resuming that head under
    /// `[spend]` opens at $1.00 again (nothing lost across the unarmed hop)
    /// and arms.
    #[tokio::test]
    async fn spend_ceiling_on_a_resume_carries_the_predecessor_figure() {
        let predecessor_id = "spent-predecessor";
        let sessions = Sessions::new();
        let log = SessionEventLog::new(predecessor_id.to_string());
        log.append(
            EventActor::System,
            EventPayload::SessionCreated {
                provider_kind: "anthropic_api".into(),
                model: "faux".into(),
                parent_session_id: None,
                branched_at_parent_event_id: None,
                usage_semantics: None,
            },
        );
        log.append(
            EventActor::User,
            EventPayload::UserMessage {
                content: "hello".into(),
            },
        );
        let usage = mu_core::agent::Usage {
            input_tokens: 1_000_000,
            output_tokens: 0,
            ..Default::default()
        };
        log.append(
            EventActor::Agent,
            EventPayload::AssistantMessageEvent {
                message: mu_core::agent::AssistantMessage {
                    content: vec![mu_core::agent::ContentBlock::Text { text: "hi".into() }],
                    stop_reason: mu_core::agent::StopReason::EndTurn,
                    usage: Some(usage),
                },
            },
        );
        log.append(
            EventActor::System,
            EventPayload::Done {
                stop_reason: mu_core::agent::StopReason::EndTurn,
                usage: Some(usage),
                turn_count: 1,
                elapsed_ms: Some(42),
            },
        );
        sessions.insert_rehydrated(predecessor_id.to_string(), Arc::new(log), None);

        let cards = spend_fixture_catalog(true);
        let resume = |di: DaemonInfo, predecessor: &str| {
            let daemon_id = di.daemon_id().to_string();
            let resp = handle_resume_session(
                Request {
                    jsonrpc: JSONRPC_VERSION.into(),
                    id: json!(1),
                    method: "session.resume".into(),
                    params: json!({
                        "session_ref": format!("{daemon_id}:{predecessor}"),
                        "provider": { "kind": "anthropic_api", "model": "faux" },
                    }),
                },
                mu_core::transport::NotificationWriter::sink(),
                sessions.clone(),
                crate::serve::factory::make_provider_factory(false, None, None),
                Arc::new(Vec::new()),
                Arc::new(Vec::new()),
                di,
            );
            let value = serde_json::to_value(&resp).expect("serialize response");
            value["result"]["session_id"]
                .as_str()
                .unwrap_or_else(|| panic!("resume must succeed, got {value}"))
                .to_string()
        };

        // hop 1: unarmed — the figure is carried all the same
        let unarmed = DaemonInfo::new("test-daemon").with_rate_cards(cards.clone());
        let head_b = resume(unarmed, predecessor_id);
        let log_b = sessions.event_log(&head_b).expect("head B log");
        assert!(spend_armed_of(&log_b).is_none(), "nothing armed on B");
        let carried = cost_carried_of(&log_b).expect("B carries A's figure");
        assert!((carried.usd - 1.0).abs() < 1e-9, "{carried:?}");
        let b = log_b.cost_projection_in(&cards);
        assert!(
            (b.session.usd - 1.0).abs() < 1e-9,
            "B opens at A's figure: {b:?}"
        );

        // a head born before the carry existed (ContinuationSeeded, no
        // CostCarried) knows only its own calls: its chain's figure is
        // unknown, and unknown is what its resume carries
        let legacy_id = "legacy-head";
        let legacy = SessionEventLog::new(legacy_id.to_string());
        legacy.append(
            EventActor::System,
            EventPayload::SessionCreated {
                provider_kind: "anthropic_api".into(),
                model: "faux".into(),
                parent_session_id: Some(predecessor_id.into()),
                branched_at_parent_event_id: Some(4),
                usage_semantics: None,
            },
        );
        legacy.append(
            EventActor::System,
            EventPayload::ContinuationSeeded {
                predecessor_session_id: predecessor_id.into(),
                branched_at_event_id: Some(4),
                messages: vec![AgentMessage::User {
                    content: "hello".into(),
                }],
            },
        );
        legacy.append(
            EventActor::System,
            EventPayload::HeadAttached {
                daemon_id: "old".into(),
                claimed_actor: "operator".into(),
                predecessor_session_id: predecessor_id.into(),
                branched_at_event_id: Some(4),
            },
        );
        sessions.insert_rehydrated(legacy_id.to_string(), Arc::new(legacy), None);
        let unarmed = DaemonInfo::new("test-daemon").with_rate_cards(cards.clone());
        let head_l = resume(unarmed, legacy_id);
        let log_l = sessions.event_log(&head_l).expect("legacy resume log");
        assert_eq!(
            cost_carried_of(&log_l).map(|c| c.basis),
            Some(mu_core::pricing::CostBasis::Unknown),
            "a legacy head's chain figure is unknown"
        );

        // hop 2: armed — restores from the whole chain, not B's own calls
        let mut config = mu_core::config::Config::default();
        config.spend.enabled = true;
        config.spend.max_usd = Some(5.0);
        let armed = DaemonInfo::new("test-daemon")
            .with_config(config)
            .with_rate_cards(cards.clone());
        let head_c = resume(armed, &head_b);
        let log_c = sessions.event_log(&head_c).expect("head C log");
        assert!(spend_armed_of(&log_c).is_some(), "C is armed");
        let carried = cost_carried_of(&log_c).expect("C carries the chain's figure");
        assert!((carried.usd - 1.0).abs() < 1e-9, "{carried:?}");
        let c = log_c.cost_projection_in(&cards);
        assert!(
            (c.session.usd - 1.0).abs() < 1e-9,
            "C opens at the chain's figure: {c:?}"
        );
    }

    /// mu-mh4 (panel finding 1): resuming a COLD/rehydrated predecessor
    /// (no live capability handle — the normal resume case) must FAIL
    /// CLOSED. The resumed session's capability must be the
    /// most-restrictive `read_only()` baseline, NOT `root()`. Falling back
    /// to root would let resume WIDEN privileges (attenuation-only-narrows
    /// violation). This pins the fix until capability persistence
    /// (mu-nqn5) lets us recover the predecessor's actual capability.
    // mu-mh4 / mu-io71s: a SAME-daemon cold resume (predecessor closed on
    // this still-running daemon, no live capability handle) FAILS CLOSED to
    // read_only — the attenuation-only-narrows invariant. A restricted
    // session closed and re-resumed on the same daemon must NOT be re-granted
    // root.
    //
    // The CROSS-daemon case (predecessor dead on a different daemon) is a
    // fresh launch and grants the launch capability — that's the path mu-solo
    // uses (it spawns its own daemon). It's covered by the end-to-end
    // mu-solo --resume smoke test (a faux session forked via mu-solo
    // --resume gets a working tool grant).
    #[tokio::test]
    async fn resume_of_same_daemon_cold_session_fails_closed() {
        use mu_core::capability::Capability;

        let predecessor_id = "cold-predecessor";
        let sessions = rehydrated_session_with_events(predecessor_id);
        assert!(
            sessions.capability(predecessor_id).is_none(),
            "precondition: rehydrated predecessor has no live capability handle",
        );

        let factory = crate::serve::factory::make_provider_factory(false, None, None);
        let tools: Arc<Vec<Arc<dyn Tool>>> = Arc::new(Vec::new());
        let di = DaemonInfo::new("test-daemon");
        let daemon_id = di.daemon_id().to_string();

        let req = Request {
            jsonrpc: JSONRPC_VERSION.into(),
            id: json!(1),
            method: "session.resume".into(),
            params: json!({
                "session_ref": format!("{daemon_id}:{predecessor_id}"),
                "provider": { "kind": "anthropic_api", "model": "faux" },
            }),
        };

        let resp = handle_resume_session(
            req,
            mu_core::transport::NotificationWriter::sink(),
            sessions.clone(),
            factory,
            tools,
            Arc::new(Vec::new()),
            di,
        );
        let value = serde_json::to_value(&resp).expect("serialize response");
        let result = value
            .get("result")
            .unwrap_or_else(|| panic!("resume must succeed, got {value}"));
        let new_id = result["session_id"]
            .as_str()
            .expect("session_id in result")
            .to_string();

        let cap_handle = sessions
            .capability(&new_id)
            .expect("resumed session has a live capability handle");
        let cap = cap_handle.lock().expect("lock capability").clone();

        // mu-mh4: same-daemon cold resume fails closed to read_only.
        assert_eq!(
            cap,
            Capability::read_only(),
            "same-daemon cold resume must fail closed to read_only (mu-mh4 invariant)",
        );
        assert_eq!(
            cap.allowed_tools,
            Some(std::collections::HashSet::new()),
            "fail-closed baseline allows no tools",
        );
    }

    // mu-io71s: a CROSS-daemon resume WITHOUT opt-in (grant_launch_capability
    // = false, the default) FAILS CLOSED to read_only — the mu-mh4 invariant.
    // The predecessor is dead on a different daemon (its log is on disk under
    // a different daemon id), and the caller did NOT explicitly grant the
    // launch capability. A restricted predecessor's log must not be re-granted
    // root without an explicit re-grant.
    #[tokio::test]
    async fn resume_of_cross_daemon_session_fails_closed_without_opt_in() {
        use mu_core::capability::Capability;

        // Set up a daemon with an events_dir, and write a predecessor log
        // under a DIFFERENT daemon id ("other-daemon").
        let tmp = tempfile::tempdir().expect("tempdir");
        let events_dir = tmp.path().to_path_buf();
        let other_daemon_dir = events_dir.join("other-daemon");
        std::fs::create_dir_all(&other_daemon_dir).expect("create other-daemon dir");

        // Write a minimal predecessor log (SessionCreated + UserMessage + Done)
        // under the other daemon.
        let predecessor_id = "cold-predecessor";
        let log = mu_core::event_log::SessionEventLog::new(predecessor_id.to_string());
        log.append(
            mu_core::event_log::EventActor::System,
            mu_core::event_log::EventPayload::SessionCreated {
                provider_kind: "anthropic_api".into(),
                model: "haiku".into(),
                parent_session_id: None,
                branched_at_parent_event_id: None,
                usage_semantics: None,
            },
        );
        log.append(
            mu_core::event_log::EventActor::User,
            mu_core::event_log::EventPayload::UserMessage {
                content: "hello".into(),
            },
        );
        log.append(
            mu_core::event_log::EventActor::System,
            mu_core::event_log::EventPayload::Done {
                stop_reason: mu_core::agent::StopReason::EndTurn,
                usage: None,
                turn_count: 1,
                elapsed_ms: Some(42),
            },
        );
        // Serialize the log to JSONL and write it under the other daemon.
        let jsonl_path = other_daemon_dir.join(format!("{predecessor_id}.jsonl"));
        let jsonl_content: Vec<String> = log
            .snapshot()
            .into_iter()
            .map(|e| serde_json::to_string(&e).expect("serialize event"))
            .collect();
        std::fs::write(&jsonl_path, jsonl_content.join("\n")).expect("write predecessor log");

        // The resuming daemon has the same events_dir (so it can read the
        // other daemon's log) but a DIFFERENT daemon id.
        let sessions = Sessions::new_with_events_dir(Some(events_dir));
        let factory = crate::serve::factory::make_provider_factory(false, None, None);
        let tools: Arc<Vec<Arc<dyn Tool>>> = Arc::new(Vec::new());
        let di = DaemonInfo::new("test-daemon");
        let daemon_id = di.daemon_id().to_string();
        assert_ne!(
            "other-daemon", daemon_id,
            "precondition: the predecessor's daemon differs from this daemon's id"
        );

        // Cross-daemon ref WITHOUT grant_launch_capability (the default).
        let req = Request {
            jsonrpc: JSONRPC_VERSION.into(),
            id: json!(1),
            method: "session.resume".into(),
            params: json!({
                "session_ref": format!("other-daemon:{predecessor_id}"),
                "provider": { "kind": "anthropic_api", "model": "faux" },
            }),
        };

        let resp = handle_resume_session(
            req,
            mu_core::transport::NotificationWriter::sink(),
            sessions.clone(),
            factory,
            tools,
            Arc::new(Vec::new()),
            di,
        );
        let value = serde_json::to_value(&resp).expect("serialize response");
        let result = value
            .get("result")
            .unwrap_or_else(|| panic!("resume must succeed, got {value}"));
        let new_id = result["session_id"]
            .as_str()
            .expect("session_id in result")
            .to_string();

        let cap_handle = sessions
            .capability(&new_id)
            .expect("resumed session has a live capability handle");
        let cap = cap_handle.lock().expect("lock capability").clone();

        // mu-io71s: cross-daemon resume WITHOUT opt-in fails closed to
        // read_only (the mu-mh4 invariant).
        assert_eq!(
            cap,
            Capability::read_only(),
            "cross-daemon resume without opt-in must fail closed to read_only (mu-mh4 invariant)",
        );
        assert_eq!(
            cap.allowed_tools,
            Some(std::collections::HashSet::new()),
            "fail-closed baseline allows no tools",
        );
    }

    // mu-io71s: a CROSS-daemon resume WITH opt-in (grant_launch_capability =
    // true) grants the launch capability (root + the daemon's launch tool
    // grant). This is the path mu-solo uses (it spawns its own daemon, so the
    // resuming daemon IS the launch authority).
    #[tokio::test]
    async fn resume_of_cross_daemon_session_grants_launch_with_opt_in() {
        // Set up a daemon with an events_dir, and write a predecessor log
        // under a DIFFERENT daemon id ("other-daemon").
        let tmp = tempfile::tempdir().expect("tempdir");
        let events_dir = tmp.path().to_path_buf();
        let other_daemon_dir = events_dir.join("other-daemon");
        std::fs::create_dir_all(&other_daemon_dir).expect("create other-daemon dir");

        let predecessor_id = "cold-predecessor";
        let log = mu_core::event_log::SessionEventLog::new(predecessor_id.to_string());
        log.append(
            mu_core::event_log::EventActor::System,
            mu_core::event_log::EventPayload::SessionCreated {
                provider_kind: "anthropic_api".into(),
                model: "haiku".into(),
                parent_session_id: None,
                branched_at_parent_event_id: None,
                usage_semantics: None,
            },
        );
        log.append(
            mu_core::event_log::EventActor::User,
            mu_core::event_log::EventPayload::UserMessage {
                content: "hello".into(),
            },
        );
        log.append(
            mu_core::event_log::EventActor::System,
            mu_core::event_log::EventPayload::Done {
                stop_reason: mu_core::agent::StopReason::EndTurn,
                usage: None,
                turn_count: 1,
                elapsed_ms: Some(42),
            },
        );
        let jsonl_path = other_daemon_dir.join(format!("{predecessor_id}.jsonl"));
        let jsonl_content: Vec<String> = log
            .snapshot()
            .into_iter()
            .map(|e| serde_json::to_string(&e).expect("serialize event"))
            .collect();
        std::fs::write(&jsonl_path, jsonl_content.join("\n")).expect("write predecessor log");

        let sessions = Sessions::new_with_events_dir(Some(events_dir));
        let factory = crate::serve::factory::make_provider_factory(false, None, None);
        // A non-empty tool list so the launch tool grant is observable.
        let tools: Arc<Vec<Arc<dyn Tool>>> =
            Arc::new(vec![Arc::new(crate::tools::ReadTool::default())]);
        let di = DaemonInfo::new("test-daemon");
        let daemon_id = di.daemon_id().to_string();
        assert_ne!(
            "other-daemon", daemon_id,
            "precondition: the predecessor's daemon differs from this daemon's id"
        );

        // Cross-daemon ref WITH grant_launch_capability = true.
        let req = Request {
            jsonrpc: JSONRPC_VERSION.into(),
            id: json!(1),
            method: "session.resume".into(),
            params: json!({
                "session_ref": format!("other-daemon:{predecessor_id}"),
                "provider": { "kind": "anthropic_api", "model": "faux" },
                "grant_launch_capability": true,
            }),
        };

        let resp = handle_resume_session(
            req,
            mu_core::transport::NotificationWriter::sink(),
            sessions.clone(),
            factory,
            tools,
            Arc::new(Vec::new()),
            di,
        );
        let value = serde_json::to_value(&resp).expect("serialize response");
        let result = value
            .get("result")
            .unwrap_or_else(|| panic!("resume must succeed, got {value}"));
        let new_id = result["session_id"]
            .as_str()
            .expect("session_id in result")
            .to_string();

        let cap_handle = sessions
            .capability(&new_id)
            .expect("resumed session has a live capability handle");
        let cap = cap_handle.lock().expect("lock capability").clone();

        // mu-io71s: cross-daemon resume WITH opt-in grants the launch
        // capability. The base is root (no side-effects ceiling, no
        // max_tool_calls), and the launch tool grant populates allowed_tools
        // from the daemon's concrete tool list.
        assert!(
            cap.max_side_effects.is_none(),
            "launch capability must not pin the side-effects ceiling; got {:?}",
            cap.max_side_effects,
        );
        assert!(
            cap.max_tool_calls_remaining.is_none(),
            "launch capability must not cap tool calls; got {:?}",
            cap.max_tool_calls_remaining,
        );
        // The launch tool grant populated allowed_tools from the daemon's
        // concrete tool list (not the empty read_only set).
        assert!(
            cap.allowed_tools.as_ref().is_some_and(|s| !s.is_empty()),
            "launch tool grant must populate allowed_tools from the daemon's tool list; got {:?}",
            cap.allowed_tools,
        );
    }

    #[test]
    fn session_stats_returns_not_found_for_unknown_session() {
        // Sanity check: nonexistent IDs still get the error shape;
        // rehydrated lookup doesn't accidentally fall through to a
        // synthetic-empty response.
        let sessions = Sessions::new();
        let req = Request {
            jsonrpc: JSONRPC_VERSION.into(),
            id: json!(3),
            method: "session.stats".into(),
            params: json!({ "session_id": "never-existed" }),
        };
        let resp = handle_session_stats(req, sessions);
        let value = serde_json::to_value(resp).expect("serialize response");
        assert!(
            value.get("error").is_some(),
            "expected an error response, got {value}"
        );
    }
}
