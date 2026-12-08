//! In-memory session registry for `mu serve`.
//!
//! All map mutations happen under a `std::sync::Mutex`. The lock is
//! NEVER held across an `await` — see `input_sender` for the
//! lock-then-clone-then-drop pattern.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use mu_core::agent::AgentInput;
use mu_core::capability::Capability;
use mu_core::context::capability_hints::LiveHintConfig;
use mu_core::context::CacheTtl;
use mu_core::event_log::SessionEventLog;
use mu_core::protocol::{ApprovalDecision, OutstandingCall, WorkerStatus};
use mu_core::session_status::SessionStatus;

use super::mailbox::MailboxState;
use super::mailbox::MailboxStateHandle;
use super::provider_status::{ProviderCallState, ProviderStatusTracker};

/// Per-session state held by the daemon.
struct SessionState {
    input_tx: mpsc::Sender<AgentInput>,
    /// Labeled task guards — the agent loop and forwarder handles, in
    /// dataflow order (bead mu-0xhja). Close runs these (bounded await,
    /// then abort) instead of dropping handles and trusting the
    /// channel-closure cascade; `labels()` answers "what is this session
    /// still holding?" without forensics.
    guards: super::guards::SessionGuards,
    /// Per-session durable-ish event log. v1 is in-memory; future
    /// work persists. The forwarder appends; readers (cumulative
    /// usage queries, future replay) snapshot via the log's own
    /// methods.
    event_log: Arc<SessionEventLog>,
    /// Outstanding `session.input_required` prompts (mu-029). Keyed
    /// by `request_id`. When the client responds via
    /// `session.respond_to_input_required`, dispatch::handle_…
    /// pulls the matching oneshot out and sends the decision; the
    /// agent loop receives it and continues.
    pending_approvals: Arc<Mutex<HashMap<String, oneshot::Sender<ApprovalDecision>>>>,
    /// Parent session if this is a delegate (mu-031). None for root
    /// sessions. Used by tree queries and future subtree rollup
    /// computations.
    #[allow(dead_code)] // Read by future tree-rollup queries.
    parent_session_id: Option<String>,
    /// What this session is allowed to do (mu-033). Wrapped in a
    /// Mutex so dispatch can decrement the tool-call budget per
    /// invocation. None on the type isn't possible — we always
    /// instantiate a Capability (root() for root sessions, attenuated
    /// for delegates). But check_allow returns a structured result
    /// so the agent loop can refuse with a specific reason.
    capability: Arc<Mutex<Capability>>,
    /// mu-f1a0: the prompt-cache TTL tier this session was created
    /// with. Read by session.set_route so a live provider/model swap
    /// preserves the tier instead of silently downgrading to 5m.
    cache_ttl: CacheTtl,
    /// Live provider-call state (mu-035 Phase D). The forwarder
    /// mirrors `AgentEvent::ProviderStatus` into this on every emit
    /// and clears it on Done/Error. Dispatch reads it to assemble
    /// `daemon.outstanding_calls` and to fill in the `was_in` field
    /// of `session.cancel_outstanding` replies.
    provider_status: Arc<Mutex<ProviderStatusTracker>>,
    /// mu-lho (mu-037 Phase 1): per-session mailbox + peer-handle
    /// state. Holds the monotonic seq counter for new posts and the
    /// peer-handle registry for handles this session has issued.
    /// Mailbox messages themselves live in the session's event log;
    /// this struct is the coordination state around them.
    mailbox: MailboxStateHandle,
    /// MCP status subscription: watch receiver for live SessionStatus
    /// updates. The forwarder sends on status-changing events; MCP
    /// subscribers clone this receiver and watch for changes.
    status_watch: Option<tokio::sync::watch::Receiver<Option<SessionStatus>>>,
    /// Fast live gate for whether the session is in (or entering)
    /// autonomous mode. The event log remains the durable source of
    /// truth; this flag closes the start_autonomous → first event race
    /// for handlers that must reject interactive asks before they enter
    /// the loop.
    autonomy_active: Arc<AtomicBool>,
    /// mu-context-limits-wire phase 2: the live context soft limit (=
    /// compaction trigger) in tokens, shared with the running agent loop.
    /// `session.set_config` stores the new value here; the loop reads it
    /// at each compaction check. `0` ⇒ unset (loop uses its config /
    /// default fallback). Wrapped so the daemon and loop share one cell.
    live_context_soft_limit: Arc<AtomicU64>,
    /// mu-0x5i: live capability-hint tunables, shared with the running
    /// agent loop. `session.get_config`/`set_config` read and write here,
    /// so `/config index.discover_injection=true` applies from the next
    /// turn without a daemon restart. `None` for a `--bare` session,
    /// which is never wired for injection at all.
    live_discover_hints: Option<Arc<LiveHintConfig>>,
}

/// A session loaded from disk at daemon startup (mu-u1ld). The
/// session is read-only — no input channel, no agent loop. Only the
/// event log + parent reference are retained, just enough to satisfy
/// `session.list`, `session.events`, and `session.stats` queries.
///
/// New asks against a rehydrated session ID return the standard
/// "session not found" error — see [`Sessions::input_sender`], which
/// only consults the live map.
struct RehydratedSession {
    event_log: Arc<SessionEventLog>,
    parent_session_id: Option<String>,
    mailbox: MailboxStateHandle,
}

/// mu-slat: a spawned worker subprocess session. Has an event log and
/// mailbox (can participate in peer.hello and receive messages) but no
/// in-process agent loop/provider — the agent runs as a child process
/// (`mu ask` or `claude -p`). The supervisor monitors the child and
/// records lifecycle events.
#[allow(dead_code)] // Fields used by worker.rs (Task 4).
pub(crate) struct SubprocessSession {
    pub event_log: Arc<SessionEventLog>,
    pub mailbox: MailboxStateHandle,
    pub parent_session_id: Option<String>,
    pub worker_name: String,
    pub status: Mutex<WorkerStatus>,
    pub started_at_unix_ms: u64,
    pub child_handle: Option<JoinHandle<()>>,
}

/// In-memory session registry. Cheap to clone (Arc-backed).
///
/// Three parallel maps:
/// - `inner` — fully live sessions (agent loop running, input channel
///   open). Created by `insert`.
/// - `workers` (mu-slat) — spawned subprocess sessions. No agent loop;
///   monitored by a supervisor task. Created by `insert_worker`.
/// - `rehydrated` (mu-u1ld) — read-only ghost sessions loaded from the
///   on-disk event log at daemon startup. Created by `insert_rehydrated`.
///
/// Listing and event-log queries see all three maps (inner > workers >
/// rehydrated on ID collision); live-state queries (input sender,
/// capability, provider status) see only `inner`. Mailbox sees inner +
/// workers + rehydrated. Removal hits all three.
#[derive(Clone)]
pub struct Sessions {
    inner: Arc<Mutex<HashMap<String, SessionState>>>,
    workers: Arc<Mutex<HashMap<String, SubprocessSession>>>,
    rehydrated: Arc<Mutex<HashMap<String, RehydratedSession>>>,
    /// Closed sessions whose tasks are still draining (bead mu-0xhja):
    /// session id → guard labels not yet joined. The detached supervisor
    /// spawned at close keeps this current; [`Self::guard_labels`] reads
    /// it so a wedged task stays visible after close instead of vanishing
    /// with the registry entry.
    draining: super::guards::DrainingMap,
    /// On-disk events root. Not hardcoded here — it's resolved elsewhere
    /// and handed in at construction: `serve::resolve_events_dir(config)`
    /// derives it from `[session].state_dir` (overridable) and
    /// `[session].persist_events_to_disk`, falling back to
    /// `serve::default_events_dir()`. Enables [`event_log`](Self::event_log)'s
    /// lazy find-by-id fallback: a past session is loaded from disk (and
    /// cached) the first time it's addressed, rather than the daemon
    /// bulk-rehydrating every log at startup (mu-lazy-session-rehydration-bh4f).
    /// `None` when persistence is off (tests / ephemeral) → no disk fallback.
    events_dir: Option<PathBuf>,
    /// mu-051 P8c: signalled when a session raises or settles an approval
    /// prompt, so the fleet registry rewrites `mu_approvals` at once
    /// instead of at its next heartbeat. Shared by every clone.
    approvals_changed: Arc<tokio::sync::Notify>,
}

/// A non-owning handle to the session registry (mu-qc08).
///
/// Long-lived per-session structures that need the registry only
/// *occasionally* — notably [`SpawnWorkerTool`](crate::tools::SpawnWorkerTool),
/// which lives inside a session's own tool list — must hold this
/// instead of a strong [`Sessions`] clone. A strong clone there is a
/// shutdown deadlock: the agent loop owns its tools, the tool would own
/// a strong ref to the map that holds the loop's *own* `input_tx`, so on
/// stdin-EOF the channel never closes, `input_rx.recv()` never returns
/// `None`, the loop never exits, and `transport::serve` hangs forever
/// (then `mu ask` SIGKILLs the daemon → non-zero exit). Holding a `Weak`
/// and upgrading only at point-of-use breaks the cycle.
#[derive(Clone)]
pub struct WeakSessions {
    inner: Weak<Mutex<HashMap<String, SessionState>>>,
    workers: Weak<Mutex<HashMap<String, SubprocessSession>>>,
    rehydrated: Weak<Mutex<HashMap<String, RehydratedSession>>>,
    draining: Weak<Mutex<HashMap<String, Vec<&'static str>>>>,
    events_dir: Option<PathBuf>,
    /// Strong: a `Notify` holds no sessions, so it cannot keep the
    /// registry alive.
    approvals_changed: Arc<tokio::sync::Notify>,
}

impl WeakSessions {
    /// Upgrade to a strong [`Sessions`]. Returns `None` if the registry
    /// has already been dropped (daemon shutting down) — callers should
    /// surface that as a clean error rather than panicking.
    pub fn upgrade(&self) -> Option<Sessions> {
        Some(Sessions {
            inner: self.inner.upgrade()?,
            workers: self.workers.upgrade()?,
            rehydrated: self.rehydrated.upgrade()?,
            draining: self.draining.upgrade()?,
            events_dir: self.events_dir.clone(),
            approvals_changed: self.approvals_changed.clone(),
        })
    }

    /// See [`Sessions::approvals_changed`].
    pub fn approvals_changed(&self) -> Arc<tokio::sync::Notify> {
        self.approvals_changed.clone()
    }
}

/// Input bundle for [`Sessions::insert`]. Mirrors `SessionState`'s
/// fields without exposing the inner struct; the caller fills this
/// in and hands ownership off. The two `JoinHandle`s are conceptually
/// "owned by the session"; storage documents lifetime intent (tokio
/// tasks run regardless of whether the handle is held).
pub struct NewSession {
    pub input_tx: mpsc::Sender<AgentInput>,
    pub forwarder: JoinHandle<()>,
    pub agent: JoinHandle<()>,
    pub event_log: Arc<SessionEventLog>,
    pub pending_approvals: Arc<Mutex<HashMap<String, oneshot::Sender<ApprovalDecision>>>>,
    pub parent_session_id: Option<String>,
    pub capability: Arc<Mutex<Capability>>,
    /// mu-f1a0: cache TTL tier the session was created with.
    pub cache_ttl: CacheTtl,
    pub provider_status: Arc<Mutex<ProviderStatusTracker>>,
    pub mailbox: MailboxStateHandle,
    pub status_watch: Option<tokio::sync::watch::Receiver<Option<SessionStatus>>>,
    /// Fast live autonomous-mode gate shared with the forwarder.
    pub autonomy_active: Arc<AtomicBool>,
    /// mu-context-limits-wire phase 2: shared live context soft limit
    /// (= compaction trigger), the same `Arc` handed to the agent loop's
    /// `SpawnArgs`. `session.set_config` writes it via
    /// [`Sessions::live_context_soft_limit`].
    pub live_context_soft_limit: Arc<AtomicU64>,
    /// mu-0x5i: the same `Arc<LiveHintConfig>` handed to the agent loop's
    /// `DiscoverHints`. `None` for `--bare` sessions (never wired).
    /// Defaults to `None` via [`NewSession::default_live_discover_hints`]
    /// for constructors that don't care.
    pub live_discover_hints: Option<Arc<LiveHintConfig>>,
}

impl NewSession {
    /// What a caller with no opinion on capability hints should pass.
    /// Spelled out so test constructors read as a deliberate "not wired"
    /// rather than an oversight.
    pub fn default_live_discover_hints() -> Option<Arc<LiveHintConfig>> {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutonomyClaimError {
    Missing,
    AlreadyActive,
}

impl Sessions {
    pub fn new() -> Self {
        Self::new_with_events_dir(None)
    }

    /// Construct a registry that knows its on-disk events root, enabling
    /// [`event_log`](Self::event_log)'s lazy find-by-id fallback
    /// (mu-lazy-session-rehydration-bh4f). Production (`mu serve`) passes
    /// the resolved events dir; tests / ephemeral daemons pass `None`.
    ///
    /// NOTE: `events_dir` is a plain (immutable) field, not shared across
    /// clones, so it must be set at construction — before the registry is
    /// cloned into the discovery backends and handler tasks.
    pub fn new_with_events_dir(events_dir: Option<PathBuf>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(HashMap::new())),
            workers: Arc::new(Mutex::new(HashMap::new())),
            rehydrated: Arc::new(Mutex::new(HashMap::new())),
            draining: Arc::new(Mutex::new(HashMap::new())),
            events_dir,
            approvals_changed: Arc::new(tokio::sync::Notify::new()),
        }
    }

    /// Create a non-owning [`WeakSessions`] handle (mu-qc08). Use this
    /// for references stored inside per-session structures that must not
    /// keep the registry alive (see [`WeakSessions`]).
    pub fn downgrade(&self) -> WeakSessions {
        WeakSessions {
            inner: Arc::downgrade(&self.inner),
            workers: Arc::downgrade(&self.workers),
            rehydrated: Arc::downgrade(&self.rehydrated),
            draining: Arc::downgrade(&self.draining),
            events_dir: self.events_dir.clone(),
            approvals_changed: self.approvals_changed.clone(),
        }
    }

    /// mu-051 P8c: the signal a session's forwarder gives when it logs an
    /// approval prompt being raised or settled; the fleet registry waits
    /// on it. See [`Self::open_approval_infos`].
    pub fn approvals_changed(&self) -> Arc<tokio::sync::Notify> {
        self.approvals_changed.clone()
    }

    /// Generate a unique session id. Counter-based; no UUID dep.
    pub fn next_id() -> String {
        static C: AtomicU64 = AtomicU64::new(1);
        format!("session-{}", C.fetch_add(1, Ordering::Relaxed))
    }

    /// Insert a new session. Caller has already spawned the agent
    /// loop and forwarder; this just stores their handles + the
    /// session's event log + the pending-approvals registry +
    /// optional parent reference for delegated sessions + the
    /// capability the session is operating under.
    pub fn insert(&self, id: String, new: NewSession) {
        if let Ok(mut map) = self.inner.lock() {
            map.insert(
                id,
                SessionState {
                    input_tx: new.input_tx,
                    // Dataflow order: the agent loop is the source (it owns
                    // the event sender), the forwarder is the sink; disposal
                    // awaits them in this order (see guards.rs module docs).
                    guards: {
                        let mut guards = super::guards::SessionGuards::new();
                        guards.push_task("agent-loop", new.agent);
                        guards.push_task("forwarder", new.forwarder);
                        guards
                    },
                    event_log: new.event_log,
                    pending_approvals: new.pending_approvals,
                    parent_session_id: new.parent_session_id,
                    capability: new.capability,
                    cache_ttl: new.cache_ttl,
                    provider_status: new.provider_status,
                    mailbox: new.mailbox,
                    status_watch: new.status_watch,
                    autonomy_active: new.autonomy_active,
                    live_context_soft_limit: new.live_context_soft_limit,
                    live_discover_hints: new.live_discover_hints,
                },
            );
        }
        // Lock poisoning here means a panic happened while another
        // task held the lock. Continuing without inserting is the
        // safest behavior — the caller's create_session will return
        // a session_id but ask_session against it will return
        // "session not found." Better than crashing the daemon.
    }

    /// Register a read-only session rehydrated from the on-disk event
    /// log at daemon startup (mu-u1ld). The session is queryable via
    /// `session.list`, `session.events`, and `session.stats`, but
    /// `ask_session` / `session.cancel_outstanding` / etc. return
    /// "session not found" because no live state exists.
    ///
    /// Collisions: if a live session already exists with the same ID
    /// (e.g. the counter-based `next_id` produced a clash with a prior
    /// run), the rehydrated entry is still recorded — but the live one
    /// takes precedence in `snapshot_for_listing` and `event_log`. New
    /// inserts via `insert` similarly shadow rehydrated entries.
    pub fn insert_rehydrated(
        &self,
        id: String,
        event_log: Arc<SessionEventLog>,
        parent_session_id: Option<String>,
    ) {
        // Reconstruct mailbox state from the event log so rehydrated
        // sessions can participate in peer.hello and receive messages.
        let mailbox = {
            let ms = MailboxState::new();
            let mut max_seq: u64 = 0;
            for ev in event_log.snapshot().iter() {
                if let mu_core::event_log::EventPayload::MailboxMessagePosted { seq, .. } =
                    &ev.payload
                {
                    if *seq > max_seq {
                        max_seq = *seq;
                    }
                }
            }
            if max_seq > 0 {
                ms.next_seq
                    .store(max_seq + 1, std::sync::atomic::Ordering::SeqCst);
            }
            Arc::new(ms)
        };
        if let Ok(mut map) = self.rehydrated.lock() {
            map.insert(
                id,
                RehydratedSession {
                    event_log,
                    parent_session_id,
                    mailbox,
                },
            );
        }
    }

    /// Clone a session's input sender, briefly locking the map.
    /// Returns None if the session doesn't exist.
    ///
    /// The lock is held only for the `.get` and `.clone` calls — both
    /// sync, both fast. No `await` runs while the lock is held.
    pub fn input_sender(&self, id: &str) -> Option<mpsc::Sender<AgentInput>> {
        self.inner.lock().ok()?.get(id).map(|s| s.input_tx.clone())
    }

    /// Ids of sessions that are actually LIVE on this daemon — the `inner`
    /// registry plus spawned `workers`. Rehydrated entries are read-only
    /// ghosts loaded from disk and deliberately excluded: presence
    /// registration (serve/presence.rs) must never claim liveness for them.
    /// Same lock-then-clone-then-drop pattern as the other accessors.
    pub fn live_session_ids(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        if let Ok(map) = self.inner.lock() {
            out.extend(map.keys().cloned());
        }
        if let Ok(map) = self.workers.lock() {
            for sid in map.keys() {
                if !out.contains(sid) {
                    out.push(sid.clone());
                }
            }
        }
        out
    }

    /// Snapshot of every session for the discovery layer. Returns
    /// `(session_id, event_log, parent_session_id)` triples. The
    /// caller derives `SessionInfo` from these. Includes both live and
    /// rehydrated (mu-u1ld) sessions. On ID collision, the live entry
    /// shadows the rehydrated one. Same lock-then-clone-then-drop
    /// pattern as the other accessors.
    pub fn snapshot_for_listing(&self) -> Vec<(String, Arc<SessionEventLog>, Option<String>)> {
        let mut out: HashMap<String, (Arc<SessionEventLog>, Option<String>)> = HashMap::new();
        // Priority: rehydrated < workers < inner (last insert wins).
        if let Ok(map) = self.rehydrated.lock() {
            for (sid, s) in map.iter() {
                out.insert(
                    sid.clone(),
                    (s.event_log.clone(), s.parent_session_id.clone()),
                );
            }
        }
        if let Ok(map) = self.workers.lock() {
            for (sid, s) in map.iter() {
                out.insert(
                    sid.clone(),
                    (s.event_log.clone(), s.parent_session_id.clone()),
                );
            }
        }
        if let Ok(map) = self.inner.lock() {
            for (sid, s) in map.iter() {
                out.insert(
                    sid.clone(),
                    (s.event_log.clone(), s.parent_session_id.clone()),
                );
            }
        }
        out.into_iter()
            .map(|(sid, (log, parent))| (sid, log, parent))
            .collect()
    }

    /// Look up only a currently active local session/worker. This deliberately
    /// excludes the bare-id rehydrated cache, whose entries may originate from
    /// another daemon directory.
    pub fn active_event_log(&self, id: &str) -> Option<Arc<SessionEventLog>> {
        if let Ok(map) = self.inner.lock() {
            if let Some(session) = map.get(id) {
                return Some(session.event_log.clone());
            }
        }
        self.workers
            .lock()
            .ok()
            .and_then(|map| map.get(id).map(|session| session.event_log.clone()))
    }

    /// Look up a session's event log in memory only — live wins on ID
    /// collision, then workers, then already-cached rehydrated entries.
    /// Does NOT touch disk. Mutating callers that must not resurrect a
    /// read-only ghost from disk just to act on it (e.g. `session.close`,
    /// which appends `SessionClosed` then removes) use THIS rather than
    /// [`event_log`](Self::event_log). Same lock-then-clone-then-drop
    /// pattern as `input_sender`. (mu-lazy-session-rehydration-bh4f)
    pub fn event_log_in_memory(&self, id: &str) -> Option<Arc<SessionEventLog>> {
        if let Ok(map) = self.inner.lock() {
            if let Some(s) = map.get(id) {
                return Some(s.event_log.clone());
            }
        }
        if let Ok(map) = self.workers.lock() {
            if let Some(s) = map.get(id) {
                return Some(s.event_log.clone());
            }
        }
        if let Ok(map) = self.rehydrated.lock() {
            if let Some(s) = map.get(id) {
                return Some(s.event_log.clone());
            }
        }
        None
    }

    /// Look up a session's event log among sessions that are suitable
    /// for durability-critical writes. Checks inner, workers, and
    /// rehydrated tiers. The rehydrated tier is gated on
    /// `has_disk_writer()` (ghosts loaded by `lazy_load_from_disk`
    /// have no writer and are excluded; the supervisor, which is
    /// rehydrated but disk-backed, is included). Inner and workers
    /// tiers are returned as-is: in production they always have disk
    /// writers (attached at session creation), but a failed
    /// `attach_disk_writer` (logged-and-ignored at creation) would
    /// slip through — callers that need a hard guarantee should check
    /// `has_disk_writer()` on the returned log.
    /// (mu-session-context-orchestration-rurq.7)
    pub fn live_event_log(&self, id: &str) -> Option<Arc<SessionEventLog>> {
        if let Ok(map) = self.inner.lock() {
            if let Some(s) = map.get(id) {
                return Some(s.event_log.clone());
            }
        }
        if let Ok(map) = self.workers.lock() {
            if let Some(s) = map.get(id) {
                return Some(s.event_log.clone());
            }
        }
        if let Ok(map) = self.rehydrated.lock() {
            if let Some(s) = map.get(id) {
                if s.event_log.has_disk_writer() {
                    return Some(s.event_log.clone());
                }
            }
        }
        None
    }

    /// Look up a session's event log, with a lazy find-by-id load from
    /// disk on a full in-memory miss (mu-lazy-session-rehydration-bh4f):
    /// the daemon no longer bulk-rehydrates every log at startup, so a
    /// past session is parsed (and cached for next time) the first time
    /// it's actually addressed — by the READ-ONLY `resume` / `recover` /
    /// `session.events` / `session.stats` paths, all of which already
    /// have the id. Returns None if the session exists nowhere. The disk
    /// read happens after all in-memory locks are dropped.
    pub fn event_log(&self, id: &str) -> Option<Arc<SessionEventLog>> {
        self.event_log_in_memory(id)
            .or_else(|| self.lazy_load_from_disk(id))
    }

    /// Does this registry keep session logs on disk?
    pub fn has_events_dir(&self) -> bool {
        self.events_dir.is_some()
    }

    /// The on-disk log of exactly `<events_dir>/<daemon>/<session>.jsonl`,
    /// when it exists. None for an ephemeral daemon, a missing file, or an
    /// id that is not a single path component.
    pub fn session_log_path(&self, daemon_id: &str, session_id: &str) -> Option<PathBuf> {
        let events_dir = self.events_dir.as_ref()?;
        if std::path::Path::new(daemon_id).file_name() != Some(std::ffi::OsStr::new(daemon_id))
            || std::path::Path::new(session_id).file_name()
                != Some(std::ffi::OsStr::new(session_id))
        {
            return None;
        }
        let path = events_dir
            .join(daemon_id)
            .join(format!("{session_id}.jsonl"));
        path.is_file().then_some(path)
    }

    /// Resolve an event log by the exact daemon/session pair. Unlike
    /// [`event_log`](Self::event_log), this never guesses across daemon
    /// directories and never lets an unrelated live bare-id collision win.
    pub fn event_log_for_daemon(
        &self,
        daemon_id: &str,
        session_id: &str,
    ) -> Option<Arc<SessionEventLog>> {
        let path = self.session_log_path(daemon_id, session_id)?;
        let (log, malformed) = SessionEventLog::from_jsonl(&path).ok()?;
        if malformed > 0 {
            tracing::warn!(
                daemon_id,
                session_id,
                malformed,
                "daemon-qualified session load skipped malformed line(s)"
            );
        }
        Some(Arc::new(log))
    }

    /// Find a past session's `<daemon>/<id>.jsonl` on disk, parse it once,
    /// cache it as a read-only rehydrated entry, and return it. `None`
    /// when no events dir is configured (tests / ephemeral) or no log
    /// with that id exists. The targeted find ([`find_session_path`])
    /// touches only daemon-dir metadata — it never enumerates or parses
    /// the other logs. (mu-lazy-session-rehydration-bh4f)
    ///
    /// [`find_session_path`]: crate::sessions_index::find_session_path
    fn lazy_load_from_disk(&self, id: &str) -> Option<Arc<SessionEventLog>> {
        let dir = self.events_dir.as_ref()?;
        let path = crate::sessions_index::find_session_path(dir, id)?;
        let (log, malformed) = match SessionEventLog::from_jsonl(&path) {
            Ok(loaded) => loaded,
            Err(e) => {
                // Don't swallow I/O failures silently — a present-but-
                // unreadable log surfacing as "session not found" hides a
                // real defect (e.g. a ragged log the resume path should
                // diagnose). mu-lazy-session-rehydration-bh4f.
                tracing::warn!(
                    session_id = id,
                    path = %path.display(),
                    error = %e,
                    "lazy session load: failed to read on-disk event log",
                );
                return None;
            }
        };
        if malformed > 0 {
            tracing::warn!(
                session_id = id,
                path = %path.display(),
                malformed,
                "lazy session load: skipped malformed event-log line(s)",
            );
        }
        let log = Arc::new(log);
        // A concurrent first-access may have parsed + cached the same id
        // while we were reading. Prefer the already-cached Arc so repeat
        // lookups stay pointer-stable and we don't double-insert (the two
        // parses are equal for a dead session, so this is purely to avoid
        // wasted work + an Arc-identity surprise). (qwen review #1)
        if let Some(existing) = self.event_log_in_memory(id) {
            return Some(existing);
        }
        // Pull parent_session_id from the SessionCreated record so cached
        // tree-queries match the old bulk-rehydration behavior. Cached
        // under the queried id (what every caller addresses it by), not
        // the log's internal session_id — so repeat lookups by that id
        // hit the cache even if a renamed file's content id drifted.
        let parent_session_id = log.snapshot().iter().find_map(|e| match &e.payload {
            mu_core::event_log::EventPayload::SessionCreated {
                parent_session_id, ..
            } => parent_session_id.clone(),
            _ => None,
        });
        self.insert_rehydrated(id.to_string(), log.clone(), parent_session_id);
        Some(log)
    }

    /// Take a pending-approval oneshot off the session's registry
    /// for `request_id`. Returns None if the request_id isn't
    /// outstanding (already answered, expired, or never existed).
    /// The caller sends a decision on the returned channel.
    pub fn take_pending_approval(
        &self,
        session_id: &str,
        request_id: &str,
    ) -> Option<oneshot::Sender<ApprovalDecision>> {
        let map = self.inner.lock().ok()?;
        let state = map.get(session_id)?;
        let mut pending = state.pending_approvals.lock().ok()?;
        pending.remove(request_id)
    }

    /// mu-051 P2: how many approval prompts the session is waiting on right
    /// now, from the registry the dispatch gate waits on. (The prompt is in
    /// the event log too since mu-051 P8a; this is the live count.)
    /// 0 for an unknown or rehydrated-only session. A poisoned lock is read
    /// through (the map is still valid), so a panic elsewhere cannot hide an
    /// open prompt.
    pub fn open_approvals(&self, session_id: &str) -> usize {
        let map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        map.get(session_id)
            .map(|state| {
                state
                    .pending_approvals
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .len()
            })
            .unwrap_or(0)
    }

    /// mu-051 P8c (spec §8): the approval prompts open on this daemon right
    /// now, oldest first, or only `only`'s. Open means the dispatch gate is
    /// still waiting on it (the live registry); the details come off the
    /// prompt's `input_required` log line. A prompt the gate has registered
    /// but whose line the forwarder has not yet written is left out: it
    /// appears once the line is written, which signals
    /// [`Self::approvals_changed`]. Rehydrated sessions have no gate and
    /// are never listed.
    pub fn open_approval_infos(
        &self,
        daemon_id: &str,
        only: Option<&str>,
    ) -> Vec<mu_core::protocol::ApprovalInfo> {
        // Collect under the registry lock, read the logs after it: a log
        // scan is never done while holding the session map.
        let open: Vec<(String, Vec<String>, Arc<SessionEventLog>)> = {
            let map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            map.iter()
                .filter(|(sid, _)| only.is_none_or(|o| o == sid.as_str()))
                .filter_map(|(sid, state)| {
                    let ids: Vec<String> = state
                        .pending_approvals
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .keys()
                        .cloned()
                        .collect();
                    (!ids.is_empty()).then(|| (sid.clone(), ids, state.event_log.clone()))
                })
                .collect()
        };
        let mut out: Vec<mu_core::protocol::ApprovalInfo> = open
            .into_iter()
            .flat_map(|(sid, ids, log)| {
                log.input_required_lines(&ids)
                    .into_iter()
                    .filter_map(move |ev| match ev.payload {
                        mu_core::event_log::EventPayload::InputRequired {
                            request_id,
                            tool_call_id,
                            tool_name,
                            arguments,
                            summary,
                            expires_at_ms,
                        } => Some(mu_core::protocol::ApprovalInfo {
                            daemon_id: daemon_id.to_string(),
                            session_id: sid.clone(),
                            request_id,
                            tool_call_id,
                            tool_name,
                            summary,
                            arguments,
                            raised_at_ms: ev.timestamp_unix_ms,
                            expires_at_ms,
                        }),
                        _ => None,
                    })
            })
            .collect();
        out.sort_by(|a, b| {
            (a.raised_at_ms, &a.session_id, &a.request_id).cmp(&(
                b.raised_at_ms,
                &b.session_id,
                &b.request_id,
            ))
        });
        out
    }

    /// Test hook: open an approval prompt the way the agent loop's dispatch
    /// gate does (`execute_tools.rs`), without running a model.
    #[cfg(test)]
    pub(crate) fn register_pending_approval_for_test(
        &self,
        session_id: &str,
        request_id: &str,
        tx: oneshot::Sender<ApprovalDecision>,
    ) -> bool {
        let Ok(map) = self.inner.lock() else {
            return false;
        };
        let Some(state) = map.get(session_id) else {
            return false;
        };
        let inserted = match state.pending_approvals.lock() {
            Ok(mut p) => {
                p.insert(request_id.to_string(), tx);
                true
            }
            Err(_) => false,
        };
        inserted
    }

    /// mu-f1a0: the cache TTL tier the session was created with.
    /// None when the session doesn't exist (or is rehydrated-only).
    pub fn cache_ttl(&self, id: &str) -> Option<CacheTtl> {
        self.inner
            .lock()
            .ok()
            .and_then(|map| map.get(id).map(|s| s.cache_ttl))
    }

    /// Look up a session's capability handle. Returns None if the
    /// session doesn't exist. Used by:
    ///   - dispatch::handle_delegate_session to compute the child's
    ///     attenuated capability from the parent's
    ///   - dispatch-time tool-call checks (future, when the agent
    ///     loop is wired to consult capabilities at execute time)
    pub fn capability(&self, id: &str) -> Option<Arc<Mutex<Capability>>> {
        self.inner
            .lock()
            .ok()?
            .get(id)
            .map(|s| s.capability.clone())
    }

    /// mu-lho (mu-037 Phase 1): handle to a session's mailbox state
    /// (seq counter + issued peer handles). Returned by clone, so
    /// dispatch handlers can hold it across awaits without keeping
    /// the registry lock.
    pub fn mailbox(&self, id: &str) -> Option<MailboxStateHandle> {
        if let Some(m) = self.inner.lock().ok()?.get(id).map(|s| s.mailbox.clone()) {
            return Some(m);
        }
        if let Some(m) = self.workers.lock().ok()?.get(id).map(|s| s.mailbox.clone()) {
            return Some(m);
        }
        self.rehydrated
            .lock()
            .ok()?
            .get(id)
            .map(|s| s.mailbox.clone())
    }

    /// Fast live check for autonomous/sleeping state. The durable event
    /// log is the audit source; this flag is deliberately only a handler
    /// gate so `ask_session` can reject before a CommandTicket enters an
    /// autonomous loop and waits indefinitely for a terminal Done.
    pub fn autonomy_active(&self, id: &str) -> bool {
        self.inner
            .lock()
            .ok()
            .and_then(|map| {
                map.get(id)
                    .map(|s| s.autonomy_active.load(Ordering::Acquire))
            })
            .unwrap_or(false)
    }

    /// Live parked-autonomy projection for handler diagnostics. This reads the
    /// in-memory session log only: a dead rehydrated session is not "parked" in
    /// the handler sense, even if an old log's last autonomy event was a wakeup.
    pub fn autonomous_sleep_status(
        &self,
        id: &str,
    ) -> Option<mu_core::event_log::AutonomousSleepStatus> {
        self.event_log_in_memory(id)?.autonomous_sleep_status()
    }

    /// Atomically claim the transition into autonomous mode and clone
    /// the input sender while holding the registry lookup stable. This
    /// closes the check-then-set race between concurrent
    /// `session.start_autonomous` calls: only one caller can flip the
    /// per-session flag from false to true.
    pub fn claim_autonomy_start(
        &self,
        id: &str,
    ) -> Result<mpsc::Sender<AgentInput>, AutonomyClaimError> {
        let Ok(map) = self.inner.lock() else {
            return Err(AutonomyClaimError::Missing);
        };
        let Some(state) = map.get(id) else {
            return Err(AutonomyClaimError::Missing);
        };
        if state
            .autonomy_active
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(AutonomyClaimError::AlreadyActive);
        }
        Ok(state.input_tx.clone())
    }

    /// Set the live autonomous gate for a session. Returns false when
    /// the session is not live.
    pub fn set_autonomy_active(&self, id: &str, active: bool) -> bool {
        let Ok(map) = self.inner.lock() else {
            return false;
        };
        let Some(state) = map.get(id) else {
            return false;
        };
        state.autonomy_active.store(active, Ordering::Release);
        true
    }

    /// Snapshot the session's live provider-call state (mu-035 Phase
    /// D). `None` when the session doesn't exist OR when no provider
    /// call is currently in flight. Used by `session.cancel_outstanding`
    /// to fill in the `was_in` field with the actual state at the
    /// moment of the request.
    pub fn provider_status_snapshot(&self, id: &str) -> Option<ProviderCallState> {
        let tracker = self
            .inner
            .lock()
            .ok()?
            .get(id)
            .map(|s| s.provider_status.clone())?;
        let snap = tracker.lock().ok()?.snapshot();
        snap
    }

    /// Get a clone of the status watch receiver for MCP subscriptions.
    pub fn status_watch(
        &self,
        id: &str,
    ) -> Option<tokio::sync::watch::Receiver<Option<SessionStatus>>> {
        self.inner.lock().ok()?.get(id)?.status_watch.clone()
    }

    /// mu-context-limits-wire phase 2: the shared live context soft-limit
    /// cell for a session, so `session.set_config` can update the
    /// compaction trigger the running loop reads. `None` if no such live
    /// session exists.
    pub fn live_context_soft_limit(&self, id: &str) -> Option<Arc<AtomicU64>> {
        self.inner
            .lock()
            .ok()?
            .get(id)
            .map(|s| s.live_context_soft_limit.clone())
    }

    /// mu-0x5i: the shared capability-hint tunables for a session, so
    /// `session.get_config`/`set_config` can read and update what the
    /// running loop uses. `None` if no such live session exists OR the
    /// session is `--bare` (never wired for injection).
    pub fn live_discover_hints(&self, id: &str) -> Option<Arc<LiveHintConfig>> {
        self.inner.lock().ok()?.get(id)?.live_discover_hints.clone()
    }

    /// Snapshot every outstanding provider call across all sessions
    /// (mu-035 Phase D). Returns one [`OutstandingCall`] per session
    /// currently in a non-idle state. Sessions that are between asks
    /// (tracker cleared) are omitted. `now_unix_ms` is used to
    /// compute `elapsed_ms`; the caller passes a single value so all
    /// elapsed fields in a snapshot are consistent.
    ///
    /// Two-phase lock pattern: snapshot the registry's handles under
    /// the registry lock, drop it, then snapshot each per-session
    /// tracker under its own lock. Each lock is held only for the
    /// duration of a sync `.clone()` or `.snapshot()`. No `await`
    /// runs while any lock is held.
    pub fn snapshot_outstanding_calls(&self, now_unix_ms: u64) -> Vec<OutstandingCall> {
        let handles: Vec<(
            String,
            Arc<SessionEventLog>,
            Arc<Mutex<ProviderStatusTracker>>,
        )> = self
            .inner
            .lock()
            .ok()
            .map(|map| {
                map.iter()
                    .map(|(sid, s)| (sid.clone(), s.event_log.clone(), s.provider_status.clone()))
                    .collect()
            })
            .unwrap_or_default();

        handles
            .iter()
            .filter_map(|(sid, log, tracker)| {
                let state = tracker.lock().ok()?.snapshot()?;
                // provider_info comes from the session's first
                // SessionCreated event log row; absent only if the
                // log was somehow truncated. Skip such sessions
                // rather than reporting empty strings.
                let (provider_kind, model) = log.provider_info()?;
                Some(OutstandingCall {
                    session_id: sid.clone(),
                    kind: state.kind,
                    provider_kind,
                    model,
                    started_at_unix_ms: state.started_at_unix_ms,
                    elapsed_ms: now_unix_ms.saturating_sub(state.started_at_unix_ms),
                })
            })
            .collect()
    }

    /// Remove a session. Dropping its `SessionState` drops the
    /// `input_tx`; the agent loop sees its input channel close and
    /// terminates naturally on the next iteration. Also evicts any
    /// rehydrated entry (mu-u1ld) under the same ID — symmetry so the
    /// session disappears from `session.list` after explicit removal.
    /// Returns true if either map had an entry.
    pub fn remove(&self, id: &str) -> bool {
        let live = match self.inner.lock() {
            Ok(mut map) => map.remove(id).is_some(),
            Err(_) => false,
        };
        let worker = match self.workers.lock() {
            Ok(mut map) => map.remove(id).is_some(),
            Err(_) => false,
        };
        let ghost = match self.rehydrated.lock() {
            Ok(mut map) => map.remove(id).is_some(),
            Err(_) => false,
        };
        live || worker || ghost
    }

    /// Remove a session and its worker / ghost entries, returning whether
    /// anything was removed. For a live session: drop the state (closing
    /// the input channel, which asks the tasks to stop), then hand the
    /// task guards to the detached supervisor — see `guards.rs`. Returns
    /// immediately; still-draining tasks stay visible via
    /// [`Self::guard_labels`].
    pub async fn remove_with_teardown(&self, id: &str) -> bool {
        let taken = match self.inner.lock() {
            Ok(mut map) => map.remove(id),
            Err(_) => None,
        };
        let live = taken.is_some();
        if let Some(state) = taken {
            // Partial move: keep the guards, drop everything else NOW —
            // input_tx closing is what asks the agent loop to finish.
            let SessionState { guards, .. } = state;
            guards.supervise(id.to_string(), Arc::clone(&self.draining));
        }
        let worker = match self.workers.lock() {
            Ok(mut map) => map.remove(id).is_some(),
            Err(_) => false,
        };
        let ghost = match self.rehydrated.lock() {
            Ok(mut map) => map.remove(id).is_some(),
            Err(_) => false,
        };
        live || worker || ghost
    }

    /// The live guard labels for a session, in registration order — the
    /// "what is this session still holding?" diagnostic (bead mu-0xhja).
    /// Live sessions report their registered guards; a CLOSED session
    /// whose tasks are still draining reports the not-yet-joined labels
    /// until the supervisor finishes. `None` once nothing is running.
    pub fn guard_labels(&self, id: &str) -> Option<Vec<&'static str>> {
        if let Some(labels) = self
            .inner
            .lock()
            .ok()?
            .get(id)
            .map(|state| state.guards.labels())
        {
            return Some(labels);
        }
        self.draining.lock().ok()?.get(id).cloned()
    }

    /// mu-slat: insert a spawned worker subprocess session.
    pub(crate) fn insert_worker(&self, id: String, session: SubprocessSession) {
        if let Ok(mut map) = self.workers.lock() {
            map.insert(id, session);
        }
    }

    /// mu-slat: look up a worker's status. Returns None if the session
    /// isn't a worker.
    pub fn worker_status(&self, id: &str) -> Option<WorkerStatus> {
        self.workers
            .lock()
            .ok()?
            .get(id)
            .and_then(|s| s.status.lock().ok().map(|st| st.clone()))
    }

    /// mu-slat: update a worker's registry status. No-op if the worker vanished.
    pub(crate) fn set_worker_status(&self, id: &str, status: WorkerStatus) {
        if let Ok(map) = self.workers.lock() {
            if let Some(session) = map.get(id) {
                if let Ok(mut current) = session.status.lock() {
                    *current = status;
                }
            }
        }
    }
}

impl Default for Sessions {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_id_is_unique() {
        let a = Sessions::next_id();
        let b = Sessions::next_id();
        assert_ne!(a, b);
        assert!(a.starts_with("session-"));
    }

    #[tokio::test]
    async fn insert_get_remove_round_trip() {
        let sessions = Sessions::new();
        let id = "test-session".to_string();

        let (tx, _rx) = mpsc::channel::<AgentInput>(1);
        let forwarder = tokio::spawn(async {});
        let agent = tokio::spawn(async {});
        let log = Arc::new(SessionEventLog::new(id.clone()));

        let approvals = Arc::new(Mutex::new(HashMap::new()));
        let cap = Arc::new(Mutex::new(Capability::root()));
        let tracker = Arc::new(Mutex::new(ProviderStatusTracker::new()));
        sessions.insert(
            id.clone(),
            NewSession {
                input_tx: tx,
                forwarder,
                agent,
                event_log: log,
                pending_approvals: approvals,
                parent_session_id: None,
                capability: cap,
                cache_ttl: CacheTtl::default(),
                provider_status: tracker,
                mailbox: Arc::new(MailboxState::new()),
                status_watch: None,
                autonomy_active: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                live_context_soft_limit: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
                live_discover_hints: None,
            },
        );
        assert!(sessions.input_sender(&id).is_some());
        assert!(sessions.event_log(&id).is_some());
        assert!(sessions.remove(&id));
        assert!(sessions.input_sender(&id).is_none());
        assert!(sessions.event_log(&id).is_none());
        assert!(!sessions.remove(&id));
    }

    #[tokio::test]
    async fn close_never_waits_and_wedged_tasks_stay_visible() {
        // bead mu-0xhja (no-timer rework): close acks immediately, never
        // kills anything, and tasks that keep running after close remain
        // inspectable via guard_labels until they actually finish.
        let sessions = Sessions::new();
        let id = "wedged-session".to_string();
        let (tx, _rx) = mpsc::channel::<AgentInput>(1);
        sessions.insert(
            id.clone(),
            NewSession {
                input_tx: tx,
                forwarder: tokio::spawn(async {
                    std::future::pending::<()>().await;
                }),
                agent: tokio::spawn(async {
                    std::future::pending::<()>().await;
                }),
                event_log: Arc::new(SessionEventLog::new(id.clone())),
                pending_approvals: Arc::new(Mutex::new(HashMap::new())),
                parent_session_id: None,
                capability: Arc::new(Mutex::new(Capability::root())),
                cache_ttl: CacheTtl::default(),
                provider_status: Arc::new(Mutex::new(ProviderStatusTracker::new())),
                mailbox: Arc::new(MailboxState::new()),
                status_watch: None,
                autonomy_active: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                live_context_soft_limit: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
                live_discover_hints: None,
            },
        );
        assert_eq!(
            sessions.guard_labels(&id),
            Some(vec!["agent-loop", "forwarder"]),
            "dataflow-ordered labels visible on a live session"
        );
        let start = std::time::Instant::now();
        assert!(sessions.remove_with_teardown(&id).await);
        // NO timer, NO abort: close returns immediately regardless of
        // wedged tasks — the drain is a detached supervisor's problem.
        assert!(
            start.elapsed() < std::time::Duration::from_millis(200),
            "close never waits on the drain"
        );
        // The wedged tasks stay VISIBLE after close (draining registry)
        // instead of being killed on a clock or vanishing with the entry.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(
            sessions.guard_labels(&id),
            Some(vec!["agent-loop", "forwarder"]),
            "still-draining tasks remain queryable after close"
        );
        assert!(sessions.input_sender(&id).is_none());
    }

    #[tokio::test]
    async fn claim_autonomy_start_flips_gate_once_and_returns_sender() {
        let sessions = Sessions::new();
        let id = "auto-claim".to_string();
        let (tx, mut rx) = mpsc::channel::<AgentInput>(2);
        sessions.insert(
            id.clone(),
            NewSession {
                input_tx: tx,
                forwarder: tokio::spawn(async {}),
                agent: tokio::spawn(async {}),
                event_log: Arc::new(SessionEventLog::new(id.clone())),
                pending_approvals: Arc::new(Mutex::new(HashMap::new())),
                parent_session_id: None,
                capability: Arc::new(Mutex::new(Capability::root())),
                cache_ttl: CacheTtl::default(),
                provider_status: Arc::new(Mutex::new(ProviderStatusTracker::new())),
                mailbox: Arc::new(MailboxState::new()),
                status_watch: None,
                autonomy_active: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                live_context_soft_limit: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
                live_discover_hints: None,
            },
        );

        let claimed = sessions
            .claim_autonomy_start(&id)
            .expect("first claim succeeds");
        assert!(sessions.autonomy_active(&id));
        assert!(
            matches!(
                sessions.claim_autonomy_start(&id),
                Err(AutonomyClaimError::AlreadyActive)
            ),
            "second claim must not enqueue a duplicate autonomous start"
        );

        claimed
            .send(AgentInput::Cancel)
            .await
            .expect("claimed sender is live");
        assert!(matches!(rx.try_recv(), Ok(AgentInput::Cancel)));

        assert!(sessions.set_autonomy_active(&id, false));
        assert!(sessions.claim_autonomy_start(&id).is_ok());
        assert!(matches!(
            sessions.claim_autonomy_start("missing"),
            Err(AutonomyClaimError::Missing)
        ));
    }

    #[tokio::test]
    async fn rehydrated_session_appears_in_listing_and_event_log() {
        // mu-u1ld: a rehydrated entry must be visible to the
        // discovery layer (snapshot_for_listing) and to event-log
        // lookups, but invisible to live-state queries.
        let sessions = Sessions::new();
        let id = "ghost-1".to_string();
        let log = Arc::new(SessionEventLog::new(id.clone()));
        sessions.insert_rehydrated(id.clone(), log, Some("parent-7".into()));

        let listing = sessions.snapshot_for_listing();
        assert_eq!(listing.len(), 1);
        assert_eq!(listing[0].0, id);
        assert_eq!(listing[0].2, Some("parent-7".into()));

        assert!(sessions.event_log(&id).is_some());

        // Agent-loop queries must NOT see rehydrated sessions —
        // ask_session against a ghost ID will fall through to the
        // standard "session not found" error.
        assert!(sessions.input_sender(&id).is_none());
        assert!(sessions.capability(&id).is_none());
        // Mailbox IS available for rehydrated sessions — they can
        // participate in peer.hello and receive messages without
        // needing a live agent loop.
        assert!(sessions.mailbox(&id).is_some());
    }

    #[tokio::test]
    async fn rehydrated_session_can_be_removed() {
        let sessions = Sessions::new();
        let id = "ghost-2".to_string();
        let log = Arc::new(SessionEventLog::new(id.clone()));
        sessions.insert_rehydrated(id.clone(), log, None);

        assert!(sessions.event_log(&id).is_some());
        assert!(sessions.remove(&id), "remove should return true for ghost");
        assert!(sessions.event_log(&id).is_none());
        assert!(!sessions.remove(&id), "removing twice should return false");
    }

    #[tokio::test]
    async fn live_session_shadows_rehydrated_on_id_collision() {
        // The counter-based `next_id` can collide with rehydrated
        // session IDs from a prior run. When both exist, the live
        // entry must take precedence in listings and event_log.
        let sessions = Sessions::new();
        let id = "session-1".to_string();

        // Rehydrated first.
        let ghost_log = Arc::new(SessionEventLog::new(id.clone()));
        sessions.insert_rehydrated(id.clone(), ghost_log.clone(), Some("ghost-parent".into()));

        // Now a live session under the same ID.
        let live_log = Arc::new(SessionEventLog::new(id.clone()));
        let (tx, _rx) = mpsc::channel::<AgentInput>(1);
        sessions.insert(
            id.clone(),
            NewSession {
                input_tx: tx,
                forwarder: tokio::spawn(async {}),
                agent: tokio::spawn(async {}),
                event_log: live_log.clone(),
                pending_approvals: Arc::new(Mutex::new(HashMap::new())),
                parent_session_id: Some("live-parent".into()),
                capability: Arc::new(Mutex::new(Capability::root())),
                cache_ttl: CacheTtl::default(),
                provider_status: Arc::new(Mutex::new(ProviderStatusTracker::new())),
                mailbox: Arc::new(MailboxState::new()),
                status_watch: None,
                autonomy_active: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                live_context_soft_limit: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
                live_discover_hints: None,
            },
        );

        let listing = sessions.snapshot_for_listing();
        assert_eq!(listing.len(), 1);
        assert_eq!(
            listing[0].2,
            Some("live-parent".into()),
            "live entry should shadow ghost in listing"
        );
        // event_log returns the live one (Arc::ptr_eq for identity).
        let got = sessions.event_log(&id).expect("event_log");
        assert!(
            Arc::ptr_eq(&got, &live_log),
            "event_log should return the live log when both exist"
        );
    }

    #[tokio::test]
    async fn take_pending_approval_round_trips_via_oneshot() {
        let sessions = Sessions::new();
        let id = "session-pending".to_string();
        let (tx, _rx) = mpsc::channel::<AgentInput>(1);
        let log = Arc::new(SessionEventLog::new(id.clone()));
        let approvals = Arc::new(Mutex::new(HashMap::new()));

        // Pre-populate one pending approval before the session is
        // even fully wired — this mirrors what the agent loop does
        // (it inserts before emitting the notification).
        let (decision_tx, decision_rx) = oneshot::channel::<ApprovalDecision>();
        approvals
            .lock()
            .unwrap()
            .insert("req-1".to_string(), decision_tx);

        let cap = Arc::new(Mutex::new(Capability::root()));
        let tracker = Arc::new(Mutex::new(ProviderStatusTracker::new()));
        sessions.insert(
            id.clone(),
            NewSession {
                input_tx: tx,
                forwarder: tokio::spawn(async {}),
                agent: tokio::spawn(async {}),
                event_log: log,
                pending_approvals: approvals,
                parent_session_id: None,
                capability: cap,
                cache_ttl: CacheTtl::default(),
                provider_status: tracker,
                mailbox: Arc::new(MailboxState::new()),
                status_watch: None,
                autonomy_active: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                live_context_soft_limit: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
                live_discover_hints: None,
            },
        );

        // Take the pending oneshot, simulating the dispatch handler.
        let sender = sessions
            .take_pending_approval(&id, "req-1")
            .expect("pending approval should be present");
        sender
            .send(ApprovalDecision::Approve)
            .expect("send decision");

        // Verify the receiver got it.
        let got = decision_rx.await.expect("recv decision");
        assert_eq!(got, ApprovalDecision::Approve);

        // Second take returns None (already consumed).
        assert!(sessions.take_pending_approval(&id, "req-1").is_none());
        // Unknown request_id returns None.
        assert!(sessions
            .take_pending_approval(&id, "req-doesnt-exist")
            .is_none());
        // Unknown session returns None.
        assert!(sessions
            .take_pending_approval("session-nope", "req-1")
            .is_none());
    }

    /// mu-035 Phase D test helper: build a session pre-populated with
    /// a SessionCreated event (so provider_info() resolves), a fresh
    /// (idle) tracker, and return its event log + tracker handle for
    /// driving from the test body.
    fn make_session_with_tracker(
        sessions: &Sessions,
        id: &str,
        provider_kind: &str,
        model: &str,
    ) -> (Arc<SessionEventLog>, Arc<Mutex<ProviderStatusTracker>>) {
        use mu_core::event_log::EventActor;
        use mu_core::event_log::EventPayload;
        let log = Arc::new(SessionEventLog::new(id.to_string()));
        log.append(
            EventActor::System,
            EventPayload::SessionCreated {
                provider_kind: provider_kind.into(),
                model: model.into(),
                parent_session_id: None,
                branched_at_parent_event_id: None,
                usage_semantics: None,
            },
        );
        let (tx, _rx) = mpsc::channel(1);
        let tracker = Arc::new(Mutex::new(ProviderStatusTracker::new()));
        sessions.insert(
            id.to_string(),
            NewSession {
                input_tx: tx,
                forwarder: tokio::spawn(async {}),
                agent: tokio::spawn(async {}),
                event_log: log.clone(),
                pending_approvals: Arc::new(Mutex::new(HashMap::new())),
                parent_session_id: None,
                capability: Arc::new(Mutex::new(Capability::root())),
                cache_ttl: CacheTtl::default(),
                provider_status: tracker.clone(),
                mailbox: Arc::new(MailboxState::new()),
                status_watch: None,
                autonomy_active: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                live_context_soft_limit: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
                live_discover_hints: None,
            },
        );
        (log, tracker)
    }

    #[tokio::test]
    async fn provider_status_snapshot_returns_none_when_idle() {
        use mu_core::protocol::ProviderStatusKind;
        let sessions = Sessions::new();
        let (_log, tracker) = make_session_with_tracker(&sessions, "s-1", "anthropic_api", "x");

        // Fresh tracker: no outstanding call.
        assert!(sessions.provider_status_snapshot("s-1").is_none());

        // Populate, then snapshot.
        tracker.lock().unwrap().enter(super::ProviderCallState {
            kind: ProviderStatusKind::Streaming,
            started_at_unix_ms: 1_000,
            tool_call_id: None,
        });
        let snap = sessions
            .provider_status_snapshot("s-1")
            .expect("state present");
        assert_eq!(snap.kind, ProviderStatusKind::Streaming);
        assert_eq!(snap.started_at_unix_ms, 1_000);

        // Clear → None again.
        tracker.lock().unwrap().clear();
        assert!(sessions.provider_status_snapshot("s-1").is_none());

        // Unknown session → None.
        assert!(sessions.provider_status_snapshot("unknown").is_none());
    }

    #[tokio::test]
    async fn snapshot_outstanding_calls_omits_idle_sessions() {
        use mu_core::protocol::ProviderStatusKind;
        let sessions = Sessions::new();
        let (_log_a, tracker_a) =
            make_session_with_tracker(&sessions, "s-a", "anthropic_api", "claude-x");
        let (_log_b, _tracker_b) =
            make_session_with_tracker(&sessions, "s-b", "openai_api", "gpt-y");

        // Only s-a has a call in flight.
        tracker_a.lock().unwrap().enter(super::ProviderCallState {
            kind: ProviderStatusKind::Streaming,
            started_at_unix_ms: 1_000,
            tool_call_id: None,
        });

        let calls = sessions.snapshot_outstanding_calls(1_500);
        assert_eq!(calls.len(), 1, "only s-a should appear");
        let c = &calls[0];
        assert_eq!(c.session_id, "s-a");
        assert_eq!(c.kind, ProviderStatusKind::Streaming);
        assert_eq!(c.provider_kind, "anthropic_api");
        assert_eq!(c.model, "claude-x");
        assert_eq!(c.started_at_unix_ms, 1_000);
        assert_eq!(c.elapsed_ms, 500);
    }

    #[tokio::test]
    async fn snapshot_outstanding_calls_uses_single_now_for_all_rows() {
        use mu_core::protocol::ProviderStatusKind;
        let sessions = Sessions::new();
        let (_log_a, tracker_a) =
            make_session_with_tracker(&sessions, "s-a", "anthropic_api", "claude-x");
        let (_log_b, tracker_b) =
            make_session_with_tracker(&sessions, "s-b", "openai_api", "gpt-y");

        tracker_a.lock().unwrap().enter(super::ProviderCallState {
            kind: ProviderStatusKind::AwaitingFirstToken,
            started_at_unix_ms: 1_000,
            tool_call_id: None,
        });
        tracker_b.lock().unwrap().enter(super::ProviderCallState {
            kind: ProviderStatusKind::ToolExecuting,
            started_at_unix_ms: 1_200,
            tool_call_id: Some("call-1".into()),
        });

        let calls = sessions.snapshot_outstanding_calls(2_000);
        assert_eq!(calls.len(), 2);
        let by_id: std::collections::HashMap<_, _> =
            calls.iter().map(|c| (c.session_id.clone(), c)).collect();
        assert_eq!(by_id["s-a"].elapsed_ms, 1_000);
        assert_eq!(by_id["s-b"].elapsed_ms, 800);
    }
}
