//! mu-l1z: centralized, layered configuration.
//!
//! Operator-controllable defaults the daemon reads at startup.
//! Replaces the prior pattern of scattered env-vars + code defaults +
//! per-session ad-hoc construction.
//!
//! ## Why this exists
//!
//! Decisions that vary by operator preference shouldn't live in
//! source code. They live in a TOML file, version-controllable,
//! editable without recompilation. Code defaults take over when the
//! file is absent or omits a field, so an operator with no config
//! file gets the same behavior as before this module landed.
//!
//! ## Layered resolution
//!
//! In ascending priority (later overlays earlier):
//!
//! 1. **Code defaults** — `Config::default()`; always present.
//! 2. **Site config** — `/etc/mu/config.toml` (optional; for shared
//!    hosts).
//! 3. **Operator config** — `~/.config/mu/config.toml` (per-user;
//!    the main one).
//! 4. **Per-daemon override** — CLI flags to `mu serve` and
//!    `mu-tui` resolved by their consumers after [`Config::load`].
//! 5. **Per-session override** — RPC params (e.g.
//!    `create_session.provider`) handled at the dispatch layer.
//!
//! Steps 1–3 happen inside [`Config::load`] via deep-merge of
//! [`toml::Value`] trees. Steps 4–5 are consumer-side: each consumer
//! is responsible for resolving its own CLI/RPC overrides against
//! the loaded [`Config`].
//!
//! ## Failure model
//!
//! Loading NEVER panics or surfaces an error to the caller. Missing
//! files are silent skips (operators without a config file are the
//! common case). Malformed TOML emits a [`tracing::warn`] and the
//! file is skipped — the daemon continues with whatever layers it
//! could load. The operator sees the warning in logs; the daemon
//! doesn't refuse to start over a broken config.
//!
//! ## What's NOT in v1
//!
//! - **Live reload** (SIGHUP / file-watch). Config is read once at
//!   startup; daemon restart picks up changes.
//! - **Config-via-RPC** (`config.get` / `config.set`). v1 is
//!   filesystem-only.
//! - **`ConfigCapability` axis** on the `Capability` model. The
//!   bead's "config = capability axis" unification is a follow-up.
//! - **`config_set` events** on the event log. The
//!   "config-changes-as-events" unification is a follow-up.

use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Top-level mu config. Loaded from TOML; every nested struct is
/// `#[serde(default)]` so partial TOML files compose cleanly with
/// code defaults.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// `[compaction]` — policy selection + judge ranking.
    pub compaction: CompactionConfig,
    /// `[providers]` — per-provider auth ranking + proxy settings.
    pub providers: ProvidersConfig,
    /// `[session]` — persistence + state-dir.
    pub session: SessionConfig,
    /// `[ui]` — TUI defaults.
    pub ui: UiConfig,
    /// `[auth]` — connect-time SASL-shaped handshake config (mu-7rk).
    pub auth: AuthConfig,
    /// `[recall]` — session-start context injection toggle.
    pub recall: RecallConfig,
    /// `[index]` — in-loop discovery/recall knobs.
    pub index: IndexConfig,
    /// `[mcp]` — outbound MCP client: servers whose tools the daemon
    /// imports at startup (mu-yc6).
    pub mcp: McpConfig,
    /// `[journal]` — command-journal durability + location (spec mu-046).
    pub journal: JournalConfig,
    /// `[routes]` — provider route-catalog discovery knobs.
    pub routes: RoutesConfig,
    /// `[dialogue]` — NOT consumed by mu-core; owned by the mu-dialogue binary
    /// (etcd-lease presence etc., mu#482). The operator config is SHARED by both
    /// mu-core (`mu ask`/daemon) and mu-dialogue, so mu-core must TOLERATE the
    /// section it does not own — otherwise `deny_unknown_fields` rejects the
    /// ENTIRE config and silently drops back to defaults (no MCP servers, no
    /// providers). Accepted-and-ignored here as opaque passthrough.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dialogue: Option<toml::Value>,
    /// `[irc]` — NOT consumed by mu-core; owned by the `mu-irc` binary (the
    /// operator's IRC client, spec mu-051 §13), which reads it strictly. It
    /// lives in this file so the IRC server's address sits beside the other
    /// service addresses. Tolerated as opaque passthrough for the same reason
    /// as `dialogue`: an unknown section drops the ENTIRE config to defaults.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub irc: Option<toml::Value>,
    /// `[spend]` — the standing spend ceiling (mu-048; off by default).
    /// See [`crate::spend::SpendConfig`].
    pub spend: crate::spend::SpendConfig,
    /// `[budget]` — RETIRED (mu-1x0ze). Its two warn thresholds were never
    /// read and the `--max-budget-usd` flag its doc cited never existed.
    /// Tolerated as opaque passthrough so a config that still carries the
    /// section loads (an unknown section drops the ENTIRE config to
    /// defaults, see `dialogue`); the loader warns once to remove it. A
    /// real spend ceiling lives under its own section when it lands.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<toml::Value>,
    /// `[[fallback]]` — RETIRED before it was ever armed (mu-cbmru). It was a
    /// SECOND roster: the ranked targets already live in
    /// `~/.config/mu/agent_roles.toml` (role → ranks, read by
    /// `scripts/agent-role`), and a fallback that disagreed with the roster
    /// would be a drift generator. Tolerated as opaque passthrough for the
    /// same reason as `budget`: an unknown section drops the ENTIRE config to
    /// defaults, and nobody's provider list should die for a section mu no
    /// longer reads. The loader warns once to remove it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fallback: Vec<toml::Value>,
    /// `[mesh]` — the daemon's NATS mesh surface (mu-wxc4): serving its
    /// JSON-RPC over the mesh (`serve/mesh.rs`), consuming the mesh
    /// `code_index` service, and joining as a dialogue agent. `enabled` is
    /// the master switch; default off, so a bare install touches no NATS.
    pub mesh: MeshConfig,
    /// `[tools]` — tools built from config rather than code: today the
    /// runner-backed, grant-gated tools of `[[tools.runner]]`
    /// (mu-aws-mi2-18xx1.4).
    pub tools: ToolsConfig,
}

/// `[tools]` section — tools the daemon builds from configuration.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ToolsConfig {
    /// `[[tools.runner]]` — runner-backed tools. Each entry becomes a tool
    /// the operator can name in `--tools`, gated on its grant.
    pub runner: Vec<RunnerToolConfig>,
    /// `[tools] record_env` (mu-09z5y): the environment variables whose
    /// VALUES a session's exec-context event records, for those its bash
    /// and watch children actually receive. Secret-named variables are
    /// never recorded by value, whatever this says. Other variables the
    /// child gets are recorded by name only. `None` uses the built-in list
    /// (`exec_context::DEFAULT_RECORD_ENV` in mu-coding); `[]` records no
    /// values at all, names only.
    ///
    /// Names match EXACTLY, case included, as environment names do on Unix
    /// (`PATH` and `path` are different variables). The secret-name check
    /// is deliberately case-insensitive, so it errs toward withholding.
    /// A value is recorded whole or not at all, and a value containing a URL
    /// (`://`) is never recorded (name only): no rule can tell a URL that
    /// carries a credential from one that doesn't. That is the only value check, so
    /// list only variables known not to carry secrets.
    /// Policy: `specs/architecture/exec-context-recording.md`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_env: Option<Vec<String>>,
}

/// One runner-backed tool (`[[tools.runner]]`, mu-aws-mi2-18xx1.4).
///
/// The tool runs `runner <grant> -- <command...>`: the runner is the
/// operator's program that resolves `grant` against a catalog mu never
/// reads and materializes the authority before exec'ing the command. mu
/// gates the tool on the session holding `grant` (`required_grant`), bounds
/// the subprocess (timeout, captured bytes) and returns a structured
/// result. The contract is `specs/mu-050-runner-tool.md`.
///
/// This is the entry type of the `[[tools.runner]]` section. That section is
/// accepted only in a build whose `Config` has a `tools` field (the wiring
/// increment adds it); in a build without one, `Config` denies unknown
/// fields, so adding the section makes the whole config fail to parse and
/// fall back to defaults. An entry looks like:
///
/// ```toml
/// [[tools.runner]]
/// name = "infra_recon"
/// description = "Read-only inventory of the sandbox account."
/// grant = "infra.scout.readonly"
/// runner = "/srv/infra/scripts/capability-run.sh"
/// command = ["scripts/recon.py", "--call-timeout", "45"]
/// cwd = "/srv/infra"
/// timeout_secs = 900
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunnerToolConfig {
    /// Tool name as the model and `--tools` see it. Must not collide with
    /// a built-in tool; the factory refuses the config if it does.
    pub name: String,
    /// Prose description for the model. The factory appends the grant.
    pub description: String,
    /// The grant the session must hold; passed to the runner verbatim.
    pub grant: String,
    /// The runner executable.
    pub runner: PathBuf,
    /// The command the runner execs after materializing the grant.
    #[serde(default)]
    pub command: Vec<String>,
    /// Working directory for the runner. `None` inherits the daemon's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    /// Outer timeout for the subprocess; it is killed past this. Also the
    /// upper bound the model may request per call.
    #[serde(default = "default_runner_timeout_secs")]
    pub timeout_secs: u64,
    /// Bytes of stdout and of stderr kept; the rest is dropped and flagged.
    /// Model-supplied `args`, echoed in the record, must also total at most
    /// this many bytes. The result reaches the model verbatim as compact JSON
    /// carrying stdout, stderr and args as strings, so one call adds at most
    /// about 3 × 6 × max_output_bytes plus the configured command and a
    /// small envelope (JSON escaping costs up to six bytes per control byte;
    /// ordinary text costs about one).
    #[serde(default = "default_runner_max_output_bytes")]
    pub max_output_bytes: usize,
    /// Seconds the output drains may keep reading after the runner exits,
    /// after a kill, or after the outer timeout, to deliver what was already
    /// written. A descendant that still holds the pipe keeps the call alive
    /// for at most this long; then the drain is abandoned and the call
    /// reports a capture timeout.
    #[serde(default = "default_runner_capture_grace_secs")]
    pub capture_grace_secs: u64,
    /// Environment variable names passed from the daemon to the runner on
    /// top of the non-secret basics (PATH, HOME, ...). Everything else is
    /// withheld, so name what the runner needs (e.g. `AWS_CONFIG_FILE`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env_passthrough: Vec<String>,
    /// Whether the model may append extra arguments (`args`) to `command`.
    /// Off by default: the command is the operator's.
    #[serde(default)]
    pub allow_args: bool,
    /// Declared side-effects class. Default `external`: the whole point of
    /// a runner tool is to reach an external system, so `read_only` and
    /// `mutating` are refused; `destructive` and `execute` are allowed.
    #[serde(default = "default_runner_side_effects")]
    pub side_effects: crate::agent::tool::SideEffects,
    /// Permission posture. Default `allow`: the grant gate is the control;
    /// set `ask` for a mutating grant.
    #[serde(default = "default_runner_permission")]
    pub permission: crate::agent::tool::PermissionLevel,
}

fn default_runner_timeout_secs() -> u64 {
    900
}

fn default_runner_max_output_bytes() -> usize {
    256 * 1024
}

fn default_runner_capture_grace_secs() -> u64 {
    2
}

fn default_runner_side_effects() -> crate::agent::tool::SideEffects {
    crate::agent::tool::SideEffects::External
}

fn default_runner_permission() -> crate::agent::tool::PermissionLevel {
    crate::agent::tool::PermissionLevel::Allow
}

/// A config layer the loader did not apply, described so it is safe to
/// print (see [`describe_toml_error`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigDrop {
    pub headline: String,
    pub detail: String,
    /// What was not applied: "that file" or "the entire config".
    pub what_dropped: &'static str,
}

/// A TOML error without the source it would quote. The error's own
/// `Display` prints the offending line, which can hold a secret (an
/// unterminated key, a token); this gives the position and the bare
/// message instead, with quoted strings in the message blanked too (a
/// type error quotes the value it rejected).
pub fn describe_toml_error(e: &toml::de::Error, source: Option<&str>) -> String {
    let message = blank_quoted(e.message());
    match (e.span(), source) {
        (Some(span), Some(text)) => {
            let before = &text[..span.start.min(text.len())];
            let line = before.matches('\n').count() + 1;
            let col = before.rsplit('\n').next().map_or(0, |l| l.chars().count()) + 1;
            format!("line {line}, column {col}: {message}")
        }
        _ => message,
    }
}

/// `message` with the contents of each double-quoted string replaced. The
/// rejected value is Debug-escaped in the message, so a backslash inside a
/// string escapes the next character (an embedded `\"` does not end it).
fn blank_quoted(message: &str) -> String {
    let mut out = String::with_capacity(message.len());
    let mut inside = false;
    let mut escaped = false;
    for c in message.chars() {
        if inside {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                out.push('…');
                out.push(c);
                inside = false;
            }
        } else {
            out.push(c);
            inside = c == '"';
        }
    }
    if inside {
        out.push('…');
    }
    out
}

/// `[mesh]` section (mu-wxc4). Off by default.
///
/// `enabled` is the MASTER switch: when false the daemon opens no NATS
/// connection at all, whatever the other flags say (they are reported as
/// ignored at boot, not silently honoured). With it on, five independent
/// capabilities each have their own flag: `serve` (inbound JSON-RPC),
/// `consume_code_index` (mesh-backed code tools), `dialogue` (agent
/// presence + DM inbox), `registry` (the fleet registry, mu-051) and
/// `events` (session events out, mu-051 P4). Before mu-mesh-consume-discovery-bj54v `enabled`
/// gated only serving and the other two ran regardless, so a config reading
/// `enabled = false` could still be on the mesh.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MeshConfig {
    /// Master switch: touch NATS at all. `false` = no mesh, full stop.
    pub enabled: bool,
    /// NATS server URL (e.g. `127.0.0.1:4222`).
    pub nats_url: String,
    /// Take client-API commands over NATS on `mu.api.v1.<daemon>.cmd` and
    /// `mu.api.v1.<daemon>.<session>.cmd` (spec mu-051 §6, P6a): the §5
    /// envelope, each command carrying a biscuit capability verified
    /// against `issuer_key`, read-only methods only for now. Defaults to
    /// `true`; without a valid `issuer_key` `mu serve` refuses to start
    /// (exit 78, `mu check-config` shows why). Set `false` for a daemon on
    /// the mesh only for its other features.
    pub serve: bool,
    /// Ignored, with a warning at startup: commands arrive on the subjects
    /// above. Kept so a config that still sets it loads.
    pub subject: String,
    /// mu-a0l6: CONSUME the mesh `code_index` service — register
    /// `code_recall`/`code_status`/`code_sources` as session tools backed by
    /// NATS request/reply (subject-addressed) instead of the
    /// `[[mcp.servers]]` HTTP import. The mesh tools register first and the
    /// MCP import skips the colliding names — but ONLY when the service is
    /// discoverable at boot; a mesh with no `code_index` responder leaves
    /// the tools to the MCP import instead of shadowing it with a dead one.
    pub consume_code_index: bool,
    /// Hex Ed25519 private key the daemon mints per-request mesh
    /// capabilities with; the mesh services must trust its public half.
    /// Required when `consume_code_index` is set (there is no anonymous
    /// access to mesh services), and for `serve`, which verifies each
    /// command's capability against its public half. Same key the fleet's `[mesh] issuer_key`
    /// config carries.
    pub issuer_key: String,
    /// mu-z0zc: join the mesh as an AGENT — presence registration plus a
    /// DM inbox (`mu.agent.<daemon_id>.dm`) whose verified messages land
    /// in the durable mailbox, and `dm`/`who` session tools. Requires
    /// `issuer_key`. Safe under enforcing auth: every DM carries its own
    /// per-message capability.
    pub dialogue: bool,
    /// mu-051 P1: register this daemon in the fleet registry — the JetStream
    /// KV bucket `mu_daemons`, one key per daemon, rewritten on a heartbeat.
    /// Needs JetStream on the NATS server.
    pub registry: bool,
    /// Registry key lifetime in seconds: the bucket's `max_age`, so a daemon
    /// that dies without deregistering disappears this long after its last
    /// heartbeat (heartbeat = a third of it). Minimum 6.
    pub registry_ttl_secs: u64,
    /// Deadline in seconds for each registry call to NATS (connect, bucket
    /// lookup, put, delete). Shutdown waits up to twice this to deregister.
    pub registry_call_timeout_secs: u64,
    /// mu-051 P4: publish every session on NATS: each line appended to its
    /// log on `mu.api.v1.<daemon>.<session>.evt.<kind>`, and the
    /// notifications a stdio client gets on `….live.<kind>`, beside the
    /// delivery to the connection that created the session. Core NATS
    /// only; nothing is stored on the server. Anyone who can subscribe on
    /// the server sees the sessions' prompts and output.
    pub events: bool,
    /// Deadline in milliseconds for each NATS call events out makes:
    /// creating the client at startup, and each publish (one that runs out
    /// of time is dropped as our own timeout; the session log keeps it).
    /// Minimum 1.
    pub events_call_timeout_ms: u64,
    /// How many log lines may wait to be published before new ones are
    /// dropped (each a gap in its session's event ids, which
    /// `session.events` fills). Minimum 1.
    pub events_queue_len: usize,
}

impl Default for MeshConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            nats_url: "127.0.0.1:4222".to_string(),
            serve: true,
            subject: String::new(),
            consume_code_index: false,
            issuer_key: String::new(),
            dialogue: false,
            registry: false,
            registry_ttl_secs: 60,
            registry_call_timeout_secs: 5,
            events: false,
            events_call_timeout_ms: 1000,
            events_queue_len: 4096,
        }
    }
}

impl MeshConfig {
    /// Take client-API commands over NATS: the master switch AND `serve`.
    pub fn serves(&self) -> bool {
        self.enabled && self.serve
    }

    /// Consume the mesh `code_index` service: the master switch AND
    /// `consume_code_index`.
    pub fn consumes_code_index(&self) -> bool {
        self.enabled && self.consume_code_index
    }

    /// Join the mesh as a dialogue agent: the master switch AND `dialogue`.
    pub fn dialogues(&self) -> bool {
        self.enabled && self.dialogue
    }

    /// Register in the fleet registry: the master switch AND `registry`.
    pub fn registers(&self) -> bool {
        self.enabled && self.registry
    }

    /// Publish session events on NATS: the master switch AND `events`.
    pub fn publishes_events(&self) -> bool {
        self.enabled && self.events
    }

    /// Capability flags that are set but inert because `enabled` is false —
    /// what boot reports as ignored so a half-configured section is never
    /// silent. Empty when the master switch is on (or nothing is set).
    pub fn ignored_when_disabled(&self) -> Vec<&'static str> {
        if self.enabled {
            return Vec::new();
        }
        let mut out = Vec::new();
        if self.consume_code_index {
            out.push("consume_code_index");
        }
        if self.dialogue {
            out.push("dialogue");
        }
        if self.registry {
            out.push("registry");
        }
        if self.events {
            out.push("events");
        }
        out
    }
}

/// `[routes]` section. Startup route-catalog discovery (mu-818c).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RoutesConfig {
    /// Probe the ollama box at daemon startup to populate the route
    /// catalog. Default `true` (production daemons with an events dir).
    /// Hermetic tests MUST set `false`: the baked-in ollama base is a
    /// private LAN address, unroutable on CI runners, so the probe's
    /// bounded connect timeout stalls boot for its full duration there
    /// (observed as pipeline_smoke response timeouts on GitHub CI).
    pub ollama_discover: bool,
}

impl Default for RoutesConfig {
    fn default() -> Self {
        Self {
            ollama_discover: true,
        }
    }
}

/// `[index]` section. Knobs for the in-loop discovery surface. (Code-index
/// recall itself is imported over MCP — see [`McpConfig`].)
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct IndexConfig {
    /// mu-kex4.6.3: rank the in-loop `discover` tool's results semantically
    /// (t4c `SemanticRanker` over an embedder) instead of the `LexicalRanker`
    /// floor. Opt-in (`false` default) because semantic ranking resolves an
    /// embedder (`ConfigEmbedder::from_config` — network/paid by default,
    /// pointable at a local Ollama via `T4C_EMBED_ENDPOINT`); `discover` is a
    /// rare orientation action, so the per-call embed cost is acceptable when
    /// enabled. On any embedder failure the tool falls back to the lexical
    /// floor, so enabling this never breaks discovery. Default `false` keeps
    /// prior behavior and keeps tests offline.
    pub semantic_discover: bool,
    /// mu-uz0n: implicit capability discovery. Each turn the daemon ranks
    /// the last user message / iteration motivation through the same
    /// ranking the `discover` tool uses and injects the top-N as a hint
    /// span — always-AVAILABLE discovery is not always-USED (observed:
    /// sessions working ON t4c never called discover), so the hints
    /// arrive in-band, no opt-in tool call needed.
    ///
    /// mu-0x5i: default flipped to `false` (OPT-IN). Shipped-on ranking was
    /// lexical-only and cut at `score > 0.0`, which surfaced near-irrelevant
    /// hits every turn; the operator's verdict was "not worth trying to use".
    /// It stays off until an operator opts in with a tuned
    /// `discover_injection_min_score_ratio`. Also suppressed by `--bare`.
    /// This flag gates BOTH halves of the feature: per-turn hints AND the
    /// unknown-tool "closest available" suggestion (which ignored it before).
    /// Sizing: machine-view one-liners, hard-capped at ~700 bytes — see
    /// [`crate::context::capability_hints::HINT_MAX_BYTES`].
    pub discover_injection: bool,
    /// mu-uz0n: top-N entries per injected hint. Keep small — the hint is
    /// a pointer surface, not documentation; the `discover` tool remains
    /// the full-list path.
    #[serde(default = "default_discover_injection_limit")]
    pub discover_injection_limit: usize,
    /// mu-0x5i: relevance floor for an injected entry, as a FRACTION OF THE
    /// BEST-SCORING HIT of that same turn (`0.0..=1.0`). `0.5` ⇒ keep only
    /// entries scoring at least half the top hit.
    ///
    /// Deliberately relative, not absolute: ranker scores are unnormalized
    /// (`tool.read` measured at `2.0`, not `0..1`) and the scale differs
    /// between the lexical floor and the semantic ranker, so an absolute
    /// threshold would silently mean something different after either
    /// changes. A ratio is scale-free and survives both.
    ///
    /// `0.0` restores the old "anything above zero" behavior. Values outside
    /// `0.0..=1.0` are clamped at use, never rejected — a bad number degrades
    /// the hint, it must not fail the turn.
    #[serde(default = "default_discover_injection_min_score_ratio")]
    pub discover_injection_min_score_ratio: f64,
    /// mu-0x5i: rank the INJECTED hints semantically rather than lexically.
    ///
    /// Separate from [`Self::semantic_discover`] on purpose: that one governs
    /// the `discover` TOOL, a rare operator-initiated orientation call where a
    /// paid embed is fine. Injection runs on EVERY turn, so sharing the knob
    /// would silently convert an occasional cost into a per-turn one.
    ///
    /// Enforced local-only: the embed is attempted only when the resolved
    /// endpoint is loopback or RFC-1918 (see
    /// [`crate::t4c_source::discover_view_semantic_local`]). A remote/paid
    /// endpoint — including the default OpenRouter one — falls back to the
    /// lexical floor instead of billing per turn.
    #[serde(default)]
    pub discover_injection_semantic: bool,
}

/// serde default helper for [`IndexConfig::discover_injection_limit`].
fn default_discover_injection_limit() -> usize {
    3
}

/// serde default helper for [`IndexConfig::discover_injection_min_score_ratio`].
///
/// `0.5` — an entry must score at least half the turn's best hit. Chosen as
/// the conservative end of "obviously related": on the measured lexical
/// scale a direct name/keyword hit lands far above a merely co-occurring
/// term, so half-of-top admits genuine near-misses and drops the filler that
/// made the shipped default noisy.
fn default_discover_injection_min_score_ratio() -> f64 {
    0.5
}

impl Default for IndexConfig {
    fn default() -> Self {
        Self {
            semantic_discover: false,
            discover_injection: false,
            discover_injection_limit: default_discover_injection_limit(),
            discover_injection_min_score_ratio: default_discover_injection_min_score_ratio(),
            discover_injection_semantic: false,
        }
    }
}

/// `[journal]` section (spec mu-046). Controls the daemon
/// control-plane command journal
/// ([`crate::command_journal::CommandJournal`]) and the session logs'
/// strict command appends.
///
/// ```toml
/// [journal]
/// fsync = "always"          # "always" | "never" — default always
/// journal_queries = true    # read-only queries are journaled too
/// # dir = "..."             # override location (tests/ephemeral daemons)
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct JournalConfig {
    /// `"always"` (default) — `sync_data()` after every command
    /// append, before the command is processed (spec mu-046 INV-1).
    /// `"never"` skips the fsync (tests / ephemeral daemons).
    /// Unrecognized values resolve to `Always` — fail durable, not
    /// fast (see [`JournalConfig::fsync_policy`]).
    pub fsync: String,
    /// Journal read-only queries (`session.list`, `daemon.stats`, …)
    /// too, not just mutating commands. Default `true` — the locked
    /// decision: the audit trail records what was ASKED, not only what
    /// changed. `false` (test/ephemeral daemons) makes the pipeline's
    /// recognized read-only query methods skip the journal entirely —
    /// no `CommandReceived`, no receipt, no fsync on the hot read path
    /// — while still flowing through the same ingest seam, auth gate,
    /// and single-writer consumer (the border doesn't open; it just
    /// stops writing for reads). Mutating commands always journal
    /// regardless of this knob. The query set is the per-method
    /// predicate in `serve/pipeline.rs` (`is_query`).
    #[serde(default = "default_true")]
    pub journal_queries: bool,
    /// Override the journal directory. `None` resolves to the
    /// platform default at runtime (`<state_dir>/journal/`, a sibling
    /// of `events/` so the session-log scanners never see it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir: Option<PathBuf>,
}

impl Default for JournalConfig {
    fn default() -> Self {
        Self {
            fsync: "always".to_string(),
            journal_queries: true,
            dir: None,
        }
    }
}

impl JournalConfig {
    /// Resolve the `fsync` string to a typed policy. Only an explicit
    /// `"never"` opts out of durability; anything else — including a
    /// typo — is `Always`, because the failure mode of a misread knob
    /// must be "slower" rather than "commands lost on crash".
    pub fn fsync_policy(&self) -> crate::command_journal::FsyncPolicy {
        if self.fsync.trim().eq_ignore_ascii_case("never") {
            crate::command_journal::FsyncPolicy::Never
        } else {
            crate::command_journal::FsyncPolicy::Always
        }
    }
}

/// `[mcp]` section (mu-yc6). Outbound MCP client: at startup the daemon
/// connects to each `[[mcp.servers]]` entry over rmcp Streamable HTTP, lists
/// its tools, and imports them as in-loop tools alongside the built-ins. Same
/// graceful-degradation posture as the rest of this file: an unreachable
/// server logs a warning and contributes nothing — never a startup failure.
///
/// ```toml
/// [[mcp.servers]]
/// name  = "code-index"
/// url   = "http://10.1.1.172:7622/mcp"
/// tools = ["code_recall", "code_status"]  # optional allowlist; omit = all
/// side_effects = "read_only"              # operator trust floor for this server
/// tool_side_effects = { code_recall = "read_only" }  # per-tool override
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct McpConfig {
    /// Master MCP switch. When false, the daemon skips outbound MCP imports
    /// AND the local MCP socket/status surface. Defaults true for long-lived
    /// daemons (`mu serve`, `mu-solo`); one-shot frontends may override it off.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Servers to connect to at daemon startup.
    pub servers: Vec<McpServerConfig>,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            servers: Vec::new(),
        }
    }
}

/// One outbound MCP server (`[[mcp.servers]]`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpServerConfig {
    /// Label used in logs and (optionally) tool-name prefixes.
    pub name: String,
    /// Streamable HTTP endpoint, e.g. `"http://10.1.1.172:7622/mcp"`.
    /// The only transport in v1; stdio / unix-socket servers are future work.
    pub url: String,
    /// Import allowlist of remote tool names. `None` imports every tool the
    /// server lists. Discovery != trust: prefer listing daily drivers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
    /// Prefix prepended to imported tool names (e.g. `"code_index."`).
    /// `None`/empty imports unprefixed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
    /// mu-cvm5 (mu-n25a Phase 4): operator-supplied side-effects
    /// classification for tools imported from this server. MCP carries no
    /// side-effects metadata, so there is NO honest source the runtime can
    /// trust — a remote `delete_everything` tool would otherwise import as
    /// benign `ReadOnly` and free-ride past a restrictive session posture.
    ///
    /// `None` (the default) means UNCLASSIFIED: imported tools fail SAFE and
    /// are treated as the most dangerous class (`Execute`), so a read-only
    /// session refuses them at the dispatch gate. An operator who has
    /// vetted a server declares its trust floor here (e.g. `"read_only"` for
    /// a code-search server) — a deliberate, auditable act, never something
    /// a remote server gets to assert about itself.
    ///
    /// Wire form is flat snake_case (`side_effects = "read_only"`), matching
    /// the `SideEffects` serde elsewhere.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub side_effects: Option<crate::agent::tool::SideEffects>,
    /// mu-cvm5: per-tool side-effects override, keyed by the tool's
    /// REMOTE name (pre-prefix, as the server lists it). Takes precedence
    /// over the server-wide `side_effects` for the named tool. Lets an
    /// operator trust most of a server at one floor while pinning a few
    /// tools higher/lower (e.g. server `read_only`, but `run_query =
    /// "external"`). Unlisted tools fall back to `side_effects`, then to
    /// the fail-safe `Execute` default.
    #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub tool_side_effects: std::collections::HashMap<String, crate::agent::tool::SideEffects>,
}

/// `[recall]` section. Controls session-start context injection — the
/// `SubprocessRecallProvider` (agent memory) + `ProjectFileRecallProvider`
/// (CLAUDE.md / AGENTS.md hierarchy) that front-load context at session start.
///
/// `enabled = false` (or the `MU_NO_RECALL` env override) turns OFF all
/// front-loaded recall, so the agent discovers context on demand instead — the
/// leaner "discover-on-demand" posture (mu's analog of claude-basic's
/// `CLAUDE_BASIC_MEM` dial). Default `true` preserves existing behavior; it also
/// keeps work context out of unrelated sessions, since nothing is pulled until a
/// task asks for it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RecallConfig {
    /// Run the session-start recall providers. `false` => no front-load.
    pub enabled: bool,
    /// mu-mu-bare-flag-fxc8: hermetic-session mode. `bare = true` goes
    /// one step beyond `enabled = false`: recall is off AND the
    /// discovery bootstrap is suppressed, so a session with no operator
    /// system prompt gets NO system prompt at all. For gate scripts,
    /// benches, and delegated workers that must not inherit operator
    /// identity or any injected default. Set via `mu ask/serve --bare`
    /// (which also forces `enabled = false`); settable in config for
    /// completeness.
    pub bare: bool,
    /// mu-zk2i: which memory-injection tier the agent-memory provider
    /// requests (`agent memory context --tier <this>`). `"identity"`
    /// (default) injects the small kernel — user-first identity rows +
    /// identity-tagged rules, ~1K tokens — with everything else
    /// reachable via the `memory_recall` tool (mu-oee9). `"full"`
    /// restores the pre-mu-zk2i four-section wall (measured 15.9K
    /// tokens = 21% of post-compaction context, session c76f6949).
    pub tier: String,
    /// mu-recall-bootloader-flag-nxpo: emit a first-position startup-
    /// orientation preamble as the FIRST recall segment, ahead of the memory
    /// and project-file providers. `false` (default) => byte-identical
    /// context to today (the experiment's A condition). Toggled per-session
    /// without editing config via the `MU_RECALL_BOOTLOADER=0/1` env override
    /// — the A/B knob for experiment bootloader-startup-ab-2026-06-06. Gated
    /// by [`Config::recall_enabled`] at the call site, so `--bare` and
    /// `MU_NO_RECALL` suppress it too. See [`DEFAULT_BOOTLOADER_TEXT`].
    pub bootloader: bool,
    /// Override text for the bootloader preamble. `None` (default) =>
    /// [`DEFAULT_BOOTLOADER_TEXT`], the operator-approved v1 wording. Only
    /// consulted when `bootloader` (or the env override) is on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bootloader_text: Option<String>,
    /// mu-recall-operator-controls-5y6a: toggle for the agent-memory
    /// provider (`SubprocessRecallProvider`) INDEPENDENTLY of the
    /// project-file provider. `true` (default) preserves today's behavior
    /// (inject the `agent memory context` kernel). Set `false` to run with
    /// ONLY the file-based project context (MU.md / AGENTS.md) and no
    /// agent.sqlite-backed injection — without disabling all recall
    /// (`enabled = false`), which would also drop the project files.
    #[serde(default = "default_true")]
    pub memory: bool,
    /// mu-recall-operator-controls-5y6a: path to the memory CLI the
    /// agent-memory provider invokes (`<this> memory context --tier <tier>`).
    /// `None` (default) => the built-in default `~/.local/bin/agent`
    /// (`SubprocessRecallProvider::default`). Set this to point mu at a
    /// different binary rather than relying on the hardcoded operator path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_binary: Option<PathBuf>,
    /// Prompt-time kx document hints. When true, each user turn runs
    /// `agent kx recall <prompt>` and injects a compact doc-pointer block after
    /// the prompt. Default false because kx recall may call the configured
    /// embedder/API; opt in only for interactive sessions where that latency/cost
    /// is intended.
    #[serde(default)]
    pub kx: bool,
    /// Path to the agent CLI used for kx recall. None => ~/.local/bin/agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kx_binary: Option<PathBuf>,
    /// Hit cap for prompt-time kx injection.
    #[serde(default = "default_kx_limit")]
    pub kx_limit: usize,
    /// Cosine floor passed to `agent kx recall --min-score`.
    #[serde(default = "default_kx_min_score")]
    pub kx_min_score: f32,
    /// mu-pcvqx: prompt-relevant memory injection. When true, each user
    /// turn runs `agent memory recall <prompt> --json` (the scored semantic
    /// path the `memory_recall` tool uses), drops hits below
    /// `memory_hints_min_score`, and injects the survivors as a compact
    /// span anchored to that user message — never re-injecting a memory
    /// still in context. This is the prompt-AWARE complement to the
    /// prompt-agnostic session-start kernel (`tier`), which cannot be
    /// relevance-filtered because it never sees a prompt. Default false:
    /// recall embeds the query through the configured embedder (~1-2 s).
    /// Uses `memory_binary`; forced off by `--bare` and `MU_NO_RECALL`.
    #[serde(default)]
    pub memory_hints: bool,
    /// Hit cap per turn for prompt-time memory injection.
    #[serde(default = "default_memory_hints_limit")]
    pub memory_hints_limit: usize,
    /// Relevance floor on the recall `score` (rank v1: cosine × trust ×
    /// freshness), applied by mu. Measured on the tool path (mu-316wl
    /// battery 3): a planted relevant memory scored 0.725, the unrelated
    /// runners-up 0.52-0.53 — 0.60 keeps the one and drops the noise.
    #[serde(default = "default_memory_hints_min_score")]
    pub memory_hints_min_score: f32,
    /// Wall-clock cap (ms) on one prompt-time `agent memory recall` call;
    /// on expiry the turn proceeds without a hint. Default 15000: the
    /// call is 1-2 s warm but ~9 s when the embedder loads cold on a
    /// session's first turn — a tighter cap silently drops the feature
    /// exactly then.
    #[serde(default = "default_memory_hints_timeout_ms")]
    pub memory_hints_timeout_ms: u64,
}

/// serde default helper: `true`. A bare `#[serde(default)]` on a `bool`
/// yields `false`, which would silently flip the memory provider OFF for
/// any config that omits the key — so `memory` needs an explicit `true`
/// default.
fn default_true() -> bool {
    true
}

fn default_kx_limit() -> usize {
    4
}

fn default_kx_min_score() -> f32 {
    0.60
}

fn default_memory_hints_limit() -> usize {
    3
}

fn default_memory_hints_min_score() -> f32 {
    0.60
}

fn default_memory_hints_timeout_ms() -> u64 {
    15_000
}

impl Default for RecallConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            bare: false,
            tier: "identity".to_string(),
            bootloader: false,
            bootloader_text: None,
            memory: true,
            memory_binary: None,
            kx: false,
            kx_binary: None,
            kx_limit: default_kx_limit(),
            kx_min_score: default_kx_min_score(),
            memory_hints: false,
            memory_hints_limit: default_memory_hints_limit(),
            memory_hints_min_score: default_memory_hints_min_score(),
            memory_hints_timeout_ms: default_memory_hints_timeout_ms(),
        }
    }
}

/// Operator-approved v1 bootloader preamble (bead
/// mu-recall-bootloader-flag-nxpo; experiment bootloader-startup-ab-2026-06-06).
/// Emitted verbatim as the first recall segment when `[recall].bootloader`
/// (or `MU_RECALL_BOOTLOADER=1`) is on and recall is enabled. Used when
/// `[recall].bootloader_text` is unset. Do NOT reword without operator
/// sign-off — the experiment's calibration depends on the exact wording.
pub const DEFAULT_BOOTLOADER_TEXT: &str = "## Bootloader\nStartup orientation, not the current task. Load it silently — do not answer or rehearse it. The next user message is the prompt. This dossier is a continuity artifact from prior sessions: testimony, not memory. Verify before relying on it; don't claim lived recollection.";

/// `[compaction]` section. Maps to the agent loop's threshold-cross
/// policy dispatch (mu-kgu.4). v1 supplies the threshold; mu-kgu.11
/// will consume `judge.ranking` to wire a live judge model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CompactionConfig {
    /// Identifier of the policy to instantiate at session creation.
    ///
    /// - `"heuristic"` (default) — [`crate::context::compaction::heuristic::SpanFamilyDropPolicy`];
    ///   drops low-retention spans when the threshold is crossed.  Best choice when no
    ///   judge model is configured.
    /// - `"hash-and-summary"` — [`crate::context::compaction::hash_summary::HashAndSummaryPolicy`];
    ///   calls a configured judge model (see [`CompactionJudgeConfig`]) to produce a
    ///   content-aware keep-list and summary span.  Falls back to the bench canned judge
    ///   (`KeepHalfJudge`) when `[compaction.judge].ranking` is empty, so no model spend
    ///   is required if you omit judge config.
    /// - `"no-compaction"` — explicit identity (pre-mu-kgu behavior); context is never
    ///   compacted regardless of threshold.
    pub default_policy: String,
    /// Global override of the **soft limit** — the token budget mu
    /// manages context against. The soft limit is, at once, the point
    /// above which the agent loop runs `compaction_policy().compact(...)`
    /// between turns, the denominator the TUI context meter fills toward,
    /// and the basis of `context_pressure_pct`. (See
    /// [`crate::session_status`] for the full vocabulary: hard limit /
    /// soft limit / fill.)
    ///
    /// Deliberately the SAME name as the per-model `context_soft_limit`
    /// in the model catalog (`models.toml`): this is that same knob at a
    /// wider scope. Precedence: this global override (if `Some`) beats the
    /// model's per-model `context_soft_limit`, which beats — as a final
    /// fallback when a model declares no soft limit — its
    /// `context_hard_limit`.
    ///
    /// `None` (the default) ⇒ each session uses its model's own
    /// `context_soft_limit` from the route catalog, so a 1M-context model
    /// and a 32k model get appropriately different budgets. `Some(n)` ⇒
    /// force every session's soft limit to `n` tokens regardless of
    /// model. Use the override only when you want one number across all
    /// models; prefer per-model `context_soft_limit` otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_soft_limit: Option<usize>,
    /// Judge model preference list (mu-kgu.11 consumer).
    pub judge: CompactionJudgeConfig,
}

impl Default for CompactionConfig {
    fn default() -> Self {
        Self {
            // mu-8bkf operator decision 2026-06-05: "default-and-warn beats
            // nothing-and-warn".  The previous "no-compaction" default meant
            // that a threshold set but no policy configured silently did nothing.
            // "heuristic" is always constructible (no judge needed) and is the
            // right safe-default for operators who set a soft-limit override
            // without reading the full compaction docs.  Explicit "no-compaction"
            // remains selectable.
            default_policy: "heuristic".to_string(),
            // None ⇒ defer to the model's per-model context_soft_limit
            // (route catalog). An explicit Some(n) is a global override.
            context_soft_limit: None,
            judge: CompactionJudgeConfig::default(),
        }
    }
}

/// `[compaction.judge]` section. Defines the ordered preference list
/// the daemon walks when picking a judge model for HashAndSummary
/// compaction. First entry whose `(provider, auth)` is available
/// wins. mu-kgu.11 implements the walk-and-fall-back logic; v1 just
/// stores the data.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CompactionJudgeConfig {
    /// Ranked list. Empty `ranking` means "no judge configured"; the
    /// HashAndSummary policy falls back to its hard-coded canned
    /// judge in that case (mu-kgu.3 behavior).
    pub ranking: Vec<JudgeRankingEntry>,
    /// `"index_keep"` (mu-kgu.7 rung-B) or `"hash_keep"` (mu-kgu.3 v1).
    pub output_mode: String,
    /// Wall-clock cap for a single judge call.
    pub timeout_secs: u64,
}

/// One entry in [`CompactionJudgeConfig::ranking`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JudgeRankingEntry {
    /// `"openrouter"`, `"anthropic"`, `"openai"`, etc. — matches the
    /// strings used in [`crate::protocol::ProviderSelector`] discriminants.
    pub provider: String,
    /// Model id passed to the provider (e.g. `"claude-haiku-4-5"`).
    pub model: String,
    /// `"api_key"` or `"oauth"`.
    pub auth: String,
}

/// `[providers]` section. Auth-source ranking + optional proxy.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProvidersConfig {
    /// Preference order for Anthropic auth (e.g. `["oauth", "api_key"]`).
    pub anthropic_auth_ranking: Vec<String>,
    /// Preference order for Openrouter auth.
    pub openrouter_auth_ranking: Vec<String>,
    /// Preference order for OpenAI Codex auth.
    pub codex_auth_ranking: Vec<String>,
    /// Optional proxy used for some providers.
    pub proxy: ProxyConfig,
    /// `[[providers.endpoints]]` — config-defined providers (mu-v8ye). Each
    /// entry names a WHERE (`base_url`) + a WIRE (`protocol`), decoupling the
    /// two so a local card running `llama-server` (openai-chat) vs `ollama`
    /// (anthropic-messages) is a config choice, not a code choice. The roster's
    /// `provider` field can then name one of these entries. Empty by default —
    /// the built-in provider names (ollama/openrouter/…) keep working.
    pub endpoints: Vec<ProviderEndpoint>,
}

/// One `[[providers.endpoints]]` entry: a named provider defined by its wire
/// protocol and endpoint rather than a hardcoded Rust module (mu-v8ye).
///
/// ```toml
/// [[providers.endpoints]]
/// name       = "card1"                       # what the roster's `provider` names
/// protocol   = "openai-chat"                 # wire: openai-chat | anthropic-messages | openai-responses
/// base_url   = "http://10.1.1.143:11435"     # scheme://host:port (path is per-protocol default)
/// # api_key_env = "CARD1_API_KEY"            # optional; omit for auth-less local servers
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderEndpoint {
    /// The provider name callers select with `--provider <name>` / the roster
    /// `provider` field. Must not collide with a built-in name.
    pub name: String,
    /// Wire protocol this endpoint speaks.
    pub protocol: ProtocolKind,
    /// Base URL (`scheme://host:port`); the request path is the protocol's
    /// default. `<NAME>_BASE_URL` (upper-cased `name`) overrides at runtime.
    pub base_url: String,
    /// Optional environment variable holding the API key. Omit for local
    /// servers that ignore auth (ollama, llama-server, vLLM).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    /// Anthropic prompt caching for `anthropic-messages` endpoints
    /// (mu-iah94). `true` = full native Anthropic dialect: `cache_control`
    /// markers (5m TTL) and adaptive thinking with effort levels. `false` =
    /// the ollama-compat dialect: no cache_control (ollama's
    /// anthropic-compatibility endpoint accepts none), on/off thinking.
    /// Omitted = inferred from auth: an endpoint with a resolved API key is
    /// treated as hosted/metered (caching ON — running one uncached cost
    /// ~10x on repeat prefixes before this knob existed), an auth-less one
    /// as a local server (caching OFF). Ignored by other protocols.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_caching: Option<bool>,
}

/// The wire protocol a provider speaks — the axis mu-v8ye splits out from the
/// provider *name*. Three implementations exist; a config entry selects one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProtocolKind {
    /// Anthropic Messages wire (`/v1/messages`). ollama ≥ v0.14 serves it with
    /// full fidelity — native tool_use, thinking blocks, top-level system.
    AnthropicMessages,
    /// OpenAI Chat Completions wire (`/v1/chat/completions`). The primary wire
    /// for local inference servers: llama.cpp `llama-server`, vLLM, LM Studio,
    /// and OpenRouter. (Replaces the old `vllm` provider name — mu-v8ye.)
    OpenaiChat,
    /// OpenAI Responses wire (`/v1/responses`). OpenAI-hosted only (server-side
    /// state, built-in tools); not something a local server offers.
    OpenaiResponses,
}

impl ProvidersConfig {
    /// Look up a config-defined endpoint by the name a caller selected.
    pub fn endpoint(&self, name: &str) -> Option<&ProviderEndpoint> {
        self.endpoints.iter().find(|e| e.name == name)
    }
}

/// Resolve a config-defined provider name to a self-contained
/// [`ProviderSelector::Configured`] (mu-v8ye): look up the
/// `[[providers.endpoints]]` entry, apply a `<NAME>_BASE_URL` runtime
/// override, and read the API key from `api_key_env` (if any) — so the wire
/// selector carries everything the factory needs.
///
/// Lives in mu-core (moved from mu-coding's factory, mu-9128) so every
/// selection surface — `mu ask`, the daemon roster path, and mu-solo's
/// profile/set_route path — resolves endpoint names through the same code.
pub fn resolve_configured_selector(
    providers: &ProvidersConfig,
    name: &str,
    model: Option<&str>,
) -> anyhow::Result<crate::protocol::ProviderSelector> {
    let Some(ep) = providers.endpoint(name) else {
        let known: Vec<&str> = providers
            .endpoints
            .iter()
            .map(|e| e.name.as_str())
            .collect();
        anyhow::bail!(
            "unknown provider: {name} (built-ins: faux, anthropic-api, openai-codex, \
             openai, openrouter, vllm, ollama; config-defined: {})",
            if known.is_empty() {
                "none".to_string()
            } else {
                known.join(", ")
            }
        );
    };
    let model = model.map(str::to_string).ok_or_else(|| {
        anyhow::anyhow!(
            "config-defined provider '{name}' requires an explicit --model (no built-in default)"
        )
    })?;
    // Runtime endpoint override: <NAME>_BASE_URL (upper-cased, non-alnum → '_').
    let env_key = format!("{}_BASE_URL", to_env_prefix(name));
    let base_url = std::env::var(&env_key)
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| ep.base_url.clone());
    let api_key = ep
        .api_key_env
        .as_ref()
        .and_then(|k| std::env::var(k).ok())
        .filter(|s| !s.is_empty())
        .unwrap_or_default();
    let protocol = match ep.protocol {
        ProtocolKind::AnthropicMessages => "anthropic-messages",
        ProtocolKind::OpenaiChat => "openai-chat",
        ProtocolKind::OpenaiResponses => "openai-responses",
    };
    Ok(crate::protocol::ProviderSelector::Configured {
        name: name.to_string(),
        protocol: protocol.to_string(),
        base_url,
        api_key,
        model,
        prompt_caching: ep.prompt_caching,
    })
}

/// Upper-case a provider name into an env-var prefix, mapping any non
/// alphanumeric character to `_` (so `card-1` → `CARD_1`).
fn to_env_prefix(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect()
}

/// `[providers.proxy]` section. When `url` is set, the listed
/// providers route through it. Used for `claude_proxy` (mu's
/// OAuth-mediating local proxy on `http://127.0.0.1:3180`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProxyConfig {
    /// `None` disables proxying.
    pub url: Option<String>,
    /// Provider names to route through the proxy.
    pub use_for: Vec<String>,
}

/// `[session]` section. Persistence + resume policy + state directory.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SessionConfig {
    /// mu-upb: write event-log JSONL to disk under
    /// `<state_dir>/events/<daemon_id>/<session_id>.jsonl`. Today's
    /// default behavior; `false` disables persistence entirely
    /// (ephemeral / tests).
    pub persist_events_to_disk: bool,
    /// mu-mh4 (future): on daemon restart, reload sessions from
    /// disk-persisted event logs. v1 defaults to `false`; the
    /// read-side machinery for resume lands in mu-mh4.
    pub resume_on_daemon_restart: bool,
    /// Root directory for daemon state (events + future
    /// compacted-snapshot blobs). `None` resolves to the platform
    /// default at runtime (typically `~/.local/share/mu`).
    pub state_dir: Option<PathBuf>,
    /// mu-779s: default cap on assistant-message turns for new sessions.
    /// `None` → use provider-aware default (20 for Anthropic, 35 for
    /// OpenAI). `Some(0)` → disable cap entirely. `Some(n)` → cap at
    /// `n` turns. Forwarded as `CreateSessionRequest.max_turns` to the
    /// daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_max_turns: Option<u32>,
    /// mu-ucjhg: how many consecutive assistant turns may consist solely
    /// of tool calls the retry/loop guard refused before the loop ends
    /// the ask. A refusal is an ordinary error tool result, so a model
    /// that keeps issuing calls the guards refuse costs one model round
    /// trip per refusal with nothing ending the ask — with the turn cap
    /// disabled the only stop was an external wall timeout. Reaching the
    /// budget ends the ask with an error the caller can see (`mu ask`
    /// prints the reason and exits non-zero). `0` disables the floor.
    pub max_guard_refusals: u32,
    /// mu-c9b2l: per-tool-call ceiling on accumulated argument bytes in a
    /// streaming provider. A model that tries to write a whole file in one
    /// call streams arguments until its output ceiling cuts the JSON
    /// mid-string; the rest of that generation is spent on output nothing
    /// can use. At this many bytes mu stops reading the response and marks
    /// the call cut, so the model gets the size back as a fact instead of a
    /// parse failure. `0` (or unset-to-`None`) reads to the ceiling as
    /// before.
    ///
    /// No field-level `#[serde(default)]` on purpose: it would beat the
    /// container default and resolve an ABSENT key to `None` — silently
    /// turning the cap off for anyone who writes any other `[session]` key.
    pub max_tool_call_bytes: Option<usize>,
    /// mu-frvot: when the turn cap is about to end an ask, spend the LAST
    /// turn under the cap as an answer turn: the model is told its budget
    /// is spent and not to call tools (tool definitions stay in the
    /// request — Anthropic requires them once the history holds tool
    /// blocks), so a model that reads first and answers last returns its
    /// answer instead of nothing. The ask still ends as `IterationCap`, so
    /// transcripts and receipts show the budget was the limit. `false`
    /// restores the pre-mu-frvot behaviour (the cap trips without invoking
    /// the model again).
    pub final_answer_turn: bool,
}

impl SessionConfig {
    /// mu-c9b2l: the effective cap, with both "no cap" spellings collapsed
    /// to `None` so callers test one thing.
    pub fn tool_call_byte_cap(&self) -> Option<usize> {
        self.max_tool_call_bytes.filter(|n| *n > 0)
    }
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            persist_events_to_disk: true,
            resume_on_daemon_restart: false,
            state_dir: None,
            default_max_turns: None,
            max_guard_refusals: crate::agent::loop_::DEFAULT_MAX_GUARD_REFUSALS,
            max_tool_call_bytes: Some(crate::agent::tool_call_cut::DEFAULT_MAX_TOOL_CALL_BYTES),
            final_answer_turn: true,
        }
    }
}

/// `[ui]` section. v1 has only `[ui.tui]`; web/inspector frontends
/// would land here later.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UiConfig {
    pub tui: TuiConfig,
}

/// `[ui.tui]` section. Defaults the TUI's `--provider` /
/// `--model` flags consult when not explicitly given.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TuiConfig {
    /// Provider kind used by the TUI's `n` (new session) shortcut.
    /// Matches the `ProviderSelector::*` discriminants
    /// (`"anthropic_api"`, `"openai_codex"`, etc.).
    pub default_provider: String,
    /// Model id used by the TUI's `n` shortcut.
    pub default_model: String,
}

impl Default for TuiConfig {
    fn default() -> Self {
        Self {
            default_provider: "anthropic_api".to_string(),
            default_model: "claude-haiku-4-5-20251001".to_string(),
        }
    }
}

/// `[auth]` section — connect-time SASL-shaped handshake configuration
/// (mu-7rk). v1 carries BEARER state only; future feature-gated
/// mechanisms (GSSAPI, OAUTHBEARER, TLS client cert) extend this enum.
///
/// Wire form is internally-tagged on `kind`:
///
/// ```toml
/// [auth]
/// kind = "bearer"
/// tokens = ["…"]
/// ```
///
/// `Debug` is manually implemented so token bytes never appear in
/// logs/diagnostics (codex review important #5).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AuthConfig {
    /// RFC 7628 BEARER token allowlist. Empty `tokens` means every
    /// BEARER attempt is rejected — the safe default for a daemon with
    /// no operator-supplied auth config.
    Bearer {
        /// Tokens accepted by the BEARER handler. Stored in plaintext
        /// in the config file — operators are expected to keep the
        /// file readable only by the daemon's user.
        tokens: Vec<String>,
    },
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self::Bearer { tokens: Vec::new() }
    }
}

impl fmt::Debug for AuthConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AuthConfig::Bearer { tokens } => f
                .debug_struct("Bearer")
                .field("tokens", &RedactedTokenList(tokens.len()))
                .finish(),
        }
    }
}

struct RedactedTokenList(usize);

impl fmt::Debug for RedactedTokenList {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[REDACTED; {} entries]", self.0)
    }
}

/// Keys whose values are secret-shaped, matched case-insensitively at
/// every depth of the config tree by [`redact_config`]. `auth.tokens`
/// is the canonical entry. This denylist MUST grow with every new
/// secret-shaped config field — a field added without an entry here
/// would land in the journal in plaintext (spec mu-046 INV-6), so
/// review it whenever a struct in this file gains a credential.
const SECRET_KEY_DENYLIST: &[&str] = &[
    "token", "tokens", "secret", "secrets", "api_key", "api_keys", "password",
];

/// spec mu-046 INV-6: secrets never hit a journal. Strips
/// secret-shaped fields — any key on [`SECRET_KEY_DENYLIST`], at any
/// depth — from a JSON projection of the config, replacing values
/// with `"[REDACTED]"` so the shape stays legible while the bytes are
/// gone. In-place because the caller has already paid for the
/// serialization (`ConfigLoaded` builds the `serde_json::Value`
/// anyway) and a mutate-then-append flow can't accidentally journal
/// the unredacted original.
pub fn redact_config(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, v) in map.iter_mut() {
                if SECRET_KEY_DENYLIST
                    .iter()
                    .any(|d| key.eq_ignore_ascii_case(d))
                {
                    *v = serde_json::Value::String("[REDACTED]".to_string());
                } else {
                    redact_config(v);
                }
            }
        }
        serde_json::Value::Array(items) => {
            for v in items.iter_mut() {
                redact_config(v);
            }
        }
        _ => {}
    }
}

impl Config {
    /// Layered TOML load. Each path is loaded if present; entries
    /// from later paths overlay earlier ones via deep-merge on the
    /// underlying [`toml::Value`] tree (so a later file's partial
    /// `[compaction]` override doesn't blow away the earlier file's
    /// `[providers]`).
    ///
    /// Missing files: silent skip (the common case for fresh installs).
    /// Malformed TOML: [`tracing::warn`] then skip that file. Never
    /// panics; never returns Err. Worst case is "all files failed to
    /// parse" → equivalent to [`Config::default`].
    pub fn load<P: AsRef<Path>>(paths: &[P]) -> Self {
        Self::load_with_sources(paths).0
    }

    /// [`Config::load`] plus source provenance (spec mu-046 WP6): the
    /// second element lists the layers that actually CONTRIBUTED to the
    /// resolved config — `"defaults"` first (always present), then the
    /// path of each file that was present AND parsed. Missing or
    /// malformed files are not listed: provenance records what was
    /// applied, not what was probed. Consumer-side overrides (env, CLI
    /// flags — resolution steps 4–5 in the module doc) append their own
    /// entries at their call sites (e.g. `"env:MU_BEARER_TOKEN"`,
    /// `"cli:--bare"` in `mu serve`'s boot path).
    ///
    /// The sources vec rides into the journal as
    /// `JournalPayload::ConfigLoaded { sources, .. }` (INV-9) — the
    /// durable answer to "where did this daemon's config come from".
    pub fn load_with_sources<P: AsRef<Path>>(paths: &[P]) -> (Self, Vec<String>) {
        // Loud, unconditional notice that operator-written config was dropped.
        // The graceful-degradation posture (missing files / unreachable MCP
        // servers contribute nothing, never fail) is right for *optional*
        // inputs — but a config the operator WROTE being silently discarded is
        // a footgun: one unknown/renamed field makes `deny_unknown_fields`
        // reject the ENTIRE file, and the old behavior was a single quiet WARN
        // before running all-defaults (every setting, every MCP server, gone).
        // This goes to ERROR-level tracing AND stderr — visible even with
        // RUST_LOG unset/filtering — plus an opt-in hard-fail.
        fn loud_config_drop(headline: &str, detail: &str, what_dropped: &str) {
            tracing::error!(error = %detail, "{headline}");
            eprintln!("\nmu: CONFIG ERROR — {headline}");
            for line in detail.lines() {
                eprintln!("    {line}");
            }
            eprintln!("    -> {what_dropped} was ignored; mu is using built-in defaults.");
            eprintln!(
                "    Fix the config and restart. (MU_CONFIG_STRICT=1 = refuse to start instead.)\n"
            );
            if std::env::var("MU_CONFIG_STRICT")
                .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                .unwrap_or(false)
            {
                std::process::exit(78); // EX_CONFIG (sysexits.h)
            }
        }

        let (config, sources, drops) = Self::load_with_sources_quiet(paths);
        for drop in &drops {
            loud_config_drop(&drop.headline, &drop.detail, drop.what_dropped);
        }
        (config, sources)
    }

    /// [`Config::load_with_sources`] without the side effects: nothing is
    /// printed and `MU_CONFIG_STRICT` never exits; each layer that was not
    /// applied comes back as a [`ConfigDrop`] for the caller to report.
    /// `mu check-config` uses this so it can always finish its report.
    pub fn load_with_sources_quiet<P: AsRef<Path>>(
        paths: &[P],
    ) -> (Self, Vec<String>, Vec<ConfigDrop>) {
        let mut drops = Vec::new();
        let mut sources: Vec<String> = vec!["defaults".to_string()];
        let mut merged: toml::Value = toml::Value::Table(Default::default());
        for p in paths {
            let path = p.as_ref();
            match std::fs::read_to_string(path) {
                Ok(content) => match content.parse::<toml::Value>() {
                    Ok(v) => {
                        deep_merge(&mut merged, v);
                        sources.push(path.display().to_string());
                    }
                    Err(e) => drops.push(ConfigDrop {
                        headline: format!(
                            "malformed config file {} (invalid TOML)",
                            path.display()
                        ),
                        detail: describe_toml_error(&e, Some(&content)),
                        what_dropped: "that file",
                    }),
                },
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    // Missing files are normal — operators may have
                    // only site config, only operator config, or
                    // neither. No warning.
                }
                Err(e) => {
                    tracing::warn!(
                        path = %path.display(),
                        error = %e,
                        "could not read mu config; falling back to defaults",
                    );
                }
            }
        }
        match merged.try_into::<Config>() {
            Ok(c) => {
                if c.budget.is_some() {
                    tracing::warn!(
                        "mu config: [budget] is retired and ignored (mu-1x0ze) — remove the section"
                    );
                }
                if !c.fallback.is_empty() {
                    tracing::warn!(
                        "mu config: [[fallback]] is retired and ignored (mu-cbmru) — the ranked \
                         roster in agent_roles.toml is the one list; remove the section"
                    );
                }
                (c, sources, drops)
            }
            Err(e) => {
                // The whole merged config is schema-invalid — almost always one
                // unknown/renamed field (deny_unknown_fields rejects the ENTIRE
                // file). Catastrophic: every setting the operator wrote, every
                // MCP server, is discarded. This is the case that silently hid
                // a broken config behind a single WARN (at-loud-config).
                drops.push(ConfigDrop {
                    headline: "mu config failed to load — your ENTIRE config was IGNORED"
                        .to_string(),
                    detail: describe_toml_error(&e, None),
                    what_dropped: "the entire config",
                });
                // The files did NOT contribute to the effective config
                // — provenance must say so.
                (Config::default(), vec!["defaults".to_string()], drops)
            }
        }
    }

    /// Standard load order:
    ///
    /// 1. `/etc/mu/config.toml` (site)
    /// 2. `$XDG_CONFIG_HOME/mu/config.toml` or `~/.config/mu/config.toml` (operator)
    ///
    /// Use this from production entry points (`mu serve`, `mu-tui`).
    /// Tests should call [`Config::load`] with explicit paths to
    /// avoid pollution from the developer's real config.
    pub fn load_default() -> Self {
        Self::load_default_with_sources().0
    }

    /// [`Config::load_default`] plus source provenance — see
    /// [`Config::load_with_sources`].
    pub fn load_default_with_sources() -> (Self, Vec<String>) {
        Self::load_with_sources(&Self::default_paths())
    }

    /// The layered config files, lowest precedence first.
    pub fn default_paths() -> Vec<PathBuf> {
        let mut paths: Vec<PathBuf> = vec![PathBuf::from("/etc/mu/config.toml")];
        if let Some(dir) = dirs::config_dir() {
            paths.push(dir.join("mu").join("config.toml"));
        }
        paths
    }

    /// The `[[tools.runner]]` entries, read STRICTLY from the same layers and
    /// with the same merge as [`Config::load`]. The general loader drops a
    /// schema-invalid config to defaults (mu-a6xrr), which would silently
    /// leave no runner tools at all; runner tools are grant-bearing, so here
    /// any error refuses: a layer that is not valid TOML (it may define
    /// runners), or a `[tools]` section that does not parse. Startup calls
    /// this and refuses to start on `Err`; `build_tools` then validates each
    /// entry. No `[tools]` section is `Ok(vec![])`.
    pub fn load_runner_tools<P: AsRef<Path>>(paths: &[P]) -> Result<Vec<RunnerToolConfig>, String> {
        let mut merged = toml::Value::Table(Default::default());
        for p in paths {
            let path = p.as_ref();
            match std::fs::read_to_string(path) {
                Ok(content) => {
                    let v: toml::Value = content.parse().map_err(|e| {
                        format!(
                            "config file {} is not valid TOML ({}); it may define [[tools.runner]], so mu refuses to start rather than run without its runner tools. Fix the file.",
                            path.display(),
                            describe_toml_error(&e, Some(&content))
                        )
                    })?;
                    deep_merge(&mut merged, v);
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("cannot read config file {}: {e}", path.display())),
            }
        }
        let Some(tools) = merged.get("tools").cloned() else {
            return Ok(Vec::new());
        };
        let tools: ToolsConfig = tools.try_into().map_err(|e| {
            format!(
                "the [tools] config section is invalid ({}); mu refuses to start rather than run without its runner tools. Fix the [[tools.runner]] entries.",
                describe_toml_error(&e, None)
            )
        })?;
        Ok(tools.runner)
    }

    /// [`Config::load_runner_tools`] over the default layers.
    pub fn load_default_runner_tools() -> Result<Vec<RunnerToolConfig>, String> {
        Self::load_runner_tools(&Self::default_paths())
    }

    /// Whether session-start recall injection should run: the `[recall].enabled`
    /// flag, unless the `MU_NO_RECALL` env var force-disables it. This is the
    /// single switch the serve loop consults before constructing the recall
    /// providers (mu's discover-on-demand dial).
    pub fn recall_enabled(&self) -> bool {
        self.recall.enabled
            && !Self::env_disables_recall(std::env::var("MU_NO_RECALL").ok().as_deref())
    }

    /// Pure parse of the `MU_NO_RECALL` override: a truthy value force-disables
    /// recall regardless of config. Split out so it's testable without touching
    /// process env.
    pub fn env_disables_recall(v: Option<&str>) -> bool {
        matches!(v.map(str::trim), Some("1" | "true" | "yes" | "on"))
    }

    /// Whether the first-position bootloader preamble should be emitted:
    /// the `[recall].bootloader` flag, with the `MU_RECALL_BOOTLOADER` env
    /// var overriding it in BOTH directions (`1` forces on, `0` forces off)
    /// so the experiment's A/B toggles per session without editing config.
    /// Callers still gate on [`recall_enabled`](Self::recall_enabled), so
    /// `--bare` / `MU_NO_RECALL` suppress the bootloader regardless of this.
    pub fn bootloader_enabled(&self) -> bool {
        Self::env_bootloader_override(std::env::var("MU_RECALL_BOOTLOADER").ok().as_deref())
            .unwrap_or(self.recall.bootloader)
    }

    /// Pure parse of the `MU_RECALL_BOOTLOADER` override. Unlike
    /// `MU_NO_RECALL` (disable-only), this is tri-state: a truthy value
    /// forces the bootloader ON, a falsy value forces it OFF, and an absent
    /// or unrecognized value (`None`) defers to config. Split out so it's
    /// testable without touching process env.
    pub fn env_bootloader_override(v: Option<&str>) -> Option<bool> {
        match v.map(str::trim) {
            Some("1" | "true" | "yes" | "on") => Some(true),
            Some("0" | "false" | "no" | "off") => Some(false),
            _ => None,
        }
    }

    /// The resolved bootloader preamble text: the operator-configured
    /// `[recall].bootloader_text` override, or [`DEFAULT_BOOTLOADER_TEXT`]
    /// when unset.
    pub fn bootloader_text(&self) -> &str {
        self.recall
            .bootloader_text
            .as_deref()
            .unwrap_or(DEFAULT_BOOTLOADER_TEXT)
    }
}

/// Recursive deep-merge of TOML values. Tables merge field-by-field
/// (recursively); scalars and arrays in `overlay` replace those in
/// `base`. Used by [`Config::load`] to layer site over operator over
/// CLI without losing fields that aren't redefined.
///
/// Arrays are replace-not-append on purpose: the typical case is the
/// judge `ranking` list, where an operator-edited file SHOULD wholesale
/// replace the site default rather than appending unwanted entries.
/// If a future use case needs per-array semantics, the call site can
/// post-process after `Config::load`.
fn deep_merge(base: &mut toml::Value, overlay: toml::Value) {
    match (base, overlay) {
        (toml::Value::Table(b), toml::Value::Table(o)) => {
            for (k, v) in o {
                if let Some(existing) = b.get_mut(&k) {
                    deep_merge(existing, v);
                } else {
                    b.insert(k, v);
                }
            }
        }
        // Scalars and arrays in `overlay` replace those in `base`.
        // Arrays specifically: see [`load_array_replace_not_append`]
        // for why replace-not-append is the chosen semantic.
        (b, o) => {
            *b = o;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// mu-cbmru: `[[fallback]]` was retired before it armed anything, but a
    /// config that still carries it must keep loading — `deny_unknown_fields`
    /// would otherwise drop EVERY setting the operator wrote (the `budget`
    /// lesson). Tolerated and ignored, never read.
    #[test]
    fn a_retired_fallback_section_does_not_destroy_the_config() {
        let c: Config = toml::from_str(
            r#"
[[fallback]]
from = "openai_codex"
to = [ { provider = "ollama", model = "qwen3.8:27b-q8_0" } ]

[session]
max_guard_refusals = 7
"#,
        )
        .expect("a config carrying the retired section still parses");
        assert_eq!(
            c.session.max_guard_refusals, 7,
            "the rest of the config survived"
        );
        assert_eq!(c.fallback.len(), 1, "tolerated as opaque passthrough");
    }

    #[test]
    fn env_prefix_maps_nonalnum_to_underscore() {
        assert_eq!(to_env_prefix("card1"), "CARD1");
        assert_eq!(to_env_prefix("card-1"), "CARD_1");
        assert_eq!(to_env_prefix("ornith.review"), "ORNITH_REVIEW");
    }

    #[test]
    fn default_config_compaction_is_heuristic() {
        // mu-8bkf: default_policy flipped from "no-compaction" to "heuristic"
        // so a threshold-configured daemon runs real compaction out of the box.
        let c = Config::default();
        assert_eq!(c.compaction.default_policy, "heuristic");
        // None by default: each session defers to its model's per-model
        // context_soft_limit rather than a global override.
        assert_eq!(c.compaction.context_soft_limit, None);
        assert!(c.session.persist_events_to_disk);
        assert!(!c.session.resume_on_daemon_restart);
        assert_eq!(c.session.state_dir, None);
        assert_eq!(c.ui.tui.default_provider, "anthropic_api");
        assert_eq!(c.ui.tui.default_model, "claude-haiku-4-5-20251001");
    }

    #[test]
    fn empty_toml_parses_to_default() {
        let c: Config = toml::from_str("").expect("empty TOML must parse");
        assert_eq!(c, Config::default());
    }

    /// `[mesh].enabled` is the master switch: sub-flags set under
    /// `enabled = false` are inert AND reported, never silently honoured
    /// (the operator's config read `enabled = false` while the daemon sat
    /// on the mesh — mu-mesh-consume-discovery-bj54v).
    #[test]
    fn mesh_enabled_is_the_master_switch() {
        let off = MeshConfig::default();
        assert!(!off.serves() && !off.consumes_code_index() && !off.dialogues());
        assert!(
            off.ignored_when_disabled().is_empty(),
            "nothing set, nothing ignored"
        );

        let c: Config =
            toml::from_str(
                "[mesh]\nenabled = false\nconsume_code_index = true\ndialogue = true\nregistry = true\nevents = true\n",
            )
            .expect("parse");
        assert!(
            !c.mesh.consumes_code_index()
                && !c.mesh.dialogues()
                && !c.mesh.registers()
                && !c.mesh.publishes_events()
        );
        assert_eq!(
            c.mesh.ignored_when_disabled(),
            vec!["consume_code_index", "dialogue", "registry", "events"]
        );

        let c: Config =
            toml::from_str("[mesh]\nenabled = true\nconsume_code_index = true\n").expect("parse");
        assert!(c.mesh.consumes_code_index());
        assert!(!c.mesh.dialogues());
        assert!(c.mesh.ignored_when_disabled().is_empty());
    }

    /// `serve` defaults on so a pre-existing `enabled = true` section keeps
    /// serving; `serve = false` is the consume/dialogue-only daemon.
    #[test]
    fn mesh_serve_defaults_on_under_enabled() {
        let c: Config = toml::from_str("[mesh]\nenabled = true\n").expect("parse");
        assert!(c.mesh.serves());
        let c: Config = toml::from_str("[mesh]\nenabled = true\nserve = false\ndialogue = true\n")
            .expect("parse");
        assert!(!c.mesh.serves());
        assert!(c.mesh.dialogues());
    }

    #[test]
    fn recall_defaults_on_and_toml_can_disable() {
        // default preserves existing always-inject behavior
        assert!(Config::default().recall.enabled);
        // operators opt into discover-on-demand via TOML
        let c: Config = toml::from_str("[recall]\nenabled = false\n").expect("parse");
        assert!(!c.recall.enabled);
    }

    #[test]
    fn session_max_guard_refusals_defaults_on_and_toml_can_disable() {
        // mu-ucjhg: the guard-refusal floor is on by default; 0 disables it.
        assert_eq!(
            Config::default().session.max_guard_refusals,
            crate::agent::loop_::DEFAULT_MAX_GUARD_REFUSALS
        );
        let c: Config = toml::from_str("[session]\nmax_guard_refusals = 0\n").expect("parse");
        assert_eq!(c.session.max_guard_refusals, 0);
    }

    #[test]
    fn session_max_tool_call_bytes_defaults_on_and_zero_disables() {
        // mu-c9b2l: the streamed-argument cap ships on; `0` reads to the
        // provider's own ceiling as before.
        let default = Config::default().session;
        assert_eq!(
            default.max_tool_call_bytes,
            Some(crate::agent::tool_call_cut::DEFAULT_MAX_TOOL_CALL_BYTES)
        );
        assert_eq!(
            default.tool_call_byte_cap(),
            Some(crate::agent::tool_call_cut::DEFAULT_MAX_TOOL_CALL_BYTES)
        );

        let zero: Config =
            toml::from_str("[session]\nmax_tool_call_bytes = 0\n").expect("parse zero");
        assert_eq!(zero.session.max_tool_call_bytes, Some(0));
        assert_eq!(
            zero.session.tool_call_byte_cap(),
            None,
            "0 disables the cap"
        );

        let tuned: Config =
            toml::from_str("[session]\nmax_tool_call_bytes = 8192\n").expect("parse override");
        assert_eq!(tuned.session.tool_call_byte_cap(), Some(8192));

        // A `[session]` table that omits the key keeps the default rather
        // than falling to the field type's `None` (which would mean "no
        // cap" — the opposite of what an operator editing an unrelated
        // session key intends).
        let other_key: Config =
            toml::from_str("[session]\nmax_guard_refusals = 3\n").expect("parse sibling key");
        assert_eq!(
            other_key.session.tool_call_byte_cap(),
            Some(crate::agent::tool_call_cut::DEFAULT_MAX_TOOL_CALL_BYTES)
        );
    }

    #[test]
    fn recall_memory_defaults_on_and_toml_can_disable() {
        // mu-recall-operator-controls-5y6a: the agent-memory provider is on by
        // default (preserves today's injection); operators opt out via TOML
        // while keeping project-file recall.
        assert!(Config::default().recall.memory);
        assert_eq!(Config::default().recall.memory_binary, None);
        let c: Config = toml::from_str("[recall]\nmemory = false\n").expect("parse memory toggle");
        assert!(!c.recall.memory);
        // composes with the other axes untouched
        assert!(c.recall.enabled);
    }

    #[test]
    fn recall_memory_stays_on_when_section_present_but_key_omitted() {
        // The `default_true` guard, pinned: a [recall] section that sets some
        // OTHER key but omits `memory` must still default it ON. Without the
        // explicit #[serde(default = "default_true")], a partial section would
        // silently flip memory OFF (a bare bool serde-default is `false`) and
        // disable the agent-memory injection for that operator — green CI, wrong
        // behavior. This test is what a future "simplify to #[serde(default)]"
        // would have to break.
        let c: Config =
            toml::from_str("[recall]\nbootloader = true\n").expect("parse partial recall");
        assert!(
            c.recall.memory,
            "memory must default ON for a [recall] section that omits the key"
        );
    }

    #[test]
    fn recall_memory_binary_toml_sets_path() {
        let c: Config = toml::from_str("[recall]\nmemory_binary = \"/opt/agent\"\n")
            .expect("parse memory_binary");
        assert_eq!(
            c.recall.memory_binary,
            Some(std::path::PathBuf::from("/opt/agent"))
        );
        // default still on so the path is actually used
        assert!(c.recall.memory);
    }

    #[test]
    fn recall_tier_defaults_to_identity_and_toml_can_restore_full() {
        // mu-zk2i: the small kernel is the new default posture.
        assert_eq!(Config::default().recall.tier, "identity");
        let c: Config = toml::from_str("[recall]\ntier = \"full\"\n").expect("parse");
        assert_eq!(c.recall.tier, "full");
        // tier composes with enabled untouched
        assert!(c.recall.enabled);
    }

    #[test]
    fn index_semantic_discover_defaults_off_and_toml_can_set() {
        // mu-kex4.6.3: semantic discover is opt-in, default off (keeps tests offline).
        assert!(!Config::default().index.semantic_discover);
        let c: Config = toml::from_str("[index]\nsemantic_discover = true\n").expect("parse");
        assert!(c.index.semantic_discover);
    }

    #[test]
    fn discover_injection_defaults_off_and_toml_can_enable() {
        // mu-0x5i: the operator's verdict on always-on was "not worth
        // trying to use", so the feature is opt-in.
        assert!(!Config::default().index.discover_injection);
        let c: Config = toml::from_str("[index]\ndiscover_injection = true\n").expect("parse");
        assert!(c.index.discover_injection);
    }

    #[test]
    fn discover_injection_false_survives_a_partial_index_section() {
        // The reported symptom was "`discover_injection = false` does not
        // disable the feature". The config layer was never the cause, and
        // this pins that: an [index] section that sets the flag OFF while
        // omitting its siblings must keep it off and still default the rest.
        let c: Config = toml::from_str("[index]\ndiscover_injection = false\n").expect("parse");
        assert!(!c.index.discover_injection);
        assert_eq!(c.index.discover_injection_limit, 3);
        assert_eq!(c.index.discover_injection_min_score_ratio, 0.5);
    }

    #[test]
    fn discover_injection_min_score_ratio_defaults_and_toml_can_set() {
        assert_eq!(
            Config::default().index.discover_injection_min_score_ratio,
            0.5
        );
        let c: Config =
            toml::from_str("[index]\ndiscover_injection_min_score_ratio = 0.8\n").expect("parse");
        assert_eq!(c.index.discover_injection_min_score_ratio, 0.8);
    }

    #[test]
    fn memory_hints_default_off_with_tuned_floor_and_toml_can_enable() {
        // mu-pcvqx: opt-in (embedder cost), and the defaults encode the
        // measured separation (0.60 floor, top-3).
        let d = Config::default();
        assert!(!d.recall.memory_hints);
        assert_eq!(d.recall.memory_hints_limit, 3);
        assert_eq!(d.recall.memory_hints_min_score, 0.60);
        assert_eq!(d.recall.memory_hints_timeout_ms, 15_000);
        let c: Config = toml::from_str(
            "[recall]\nmemory_hints = true\nmemory_hints_limit = 2\nmemory_hints_min_score = 0.65\nmemory_hints_timeout_ms = 4000\n",
        )
        .expect("parse");
        assert!(c.recall.memory_hints);
        assert_eq!(c.recall.memory_hints_limit, 2);
        assert_eq!(c.recall.memory_hints_min_score, 0.65);
        assert_eq!(c.recall.memory_hints_timeout_ms, 4000);
        // A partial [recall] section keeps the defaults for the rest.
        let p: Config = toml::from_str("[recall]\nmemory_hints = true\n").expect("parse");
        assert_eq!(p.recall.memory_hints_limit, 3);
        assert_eq!(p.recall.memory_hints_min_score, 0.60);
    }

    #[test]
    fn discover_injection_semantic_is_independent_of_semantic_discover() {
        // Sharing one knob would turn a rare paid embed (the `discover`
        // TOOL) into a per-turn one (injection). They must not be coupled.
        let c: Config = toml::from_str("[index]\nsemantic_discover = true\n").expect("parse");
        assert!(c.index.semantic_discover);
        assert!(
            !c.index.discover_injection_semantic,
            "enabling the tool's semantic ranking must not enable per-turn embedding"
        );
    }

    #[test]
    fn mcp_servers_default_empty_and_toml_can_configure() {
        assert!(Config::default().mcp.enabled);
        assert!(Config::default().mcp.servers.is_empty());
        let disabled: Config = toml::from_str("[mcp]\nenabled = false\n").expect("parse");
        assert!(!disabled.mcp.enabled);
        let c: Config = toml::from_str(
            "[[mcp.servers]]\n\
             name = \"code-index\"\n\
             url = \"http://127.0.0.1:7622/mcp\"\n\
             tools = [\"code_recall\"]\n",
        )
        .expect("parse");
        assert_eq!(c.mcp.servers.len(), 1);
        let s = &c.mcp.servers[0];
        assert_eq!(s.name, "code-index");
        assert_eq!(s.url, "http://127.0.0.1:7622/mcp");
        assert_eq!(s.tools.as_deref(), Some(&["code_recall".to_owned()][..]));
        assert_eq!(s.prefix, None);
        // mu-cvm5: classification fields default to unset (fail-safe upstream).
        assert_eq!(s.side_effects, None);
        assert!(s.tool_side_effects.is_empty());
    }

    #[test]
    fn mcp_server_side_effects_classification_parses() {
        // mu-cvm5 (mu-n25a Phase 4): operator can declare a server-wide
        // side-effects floor and per-tool overrides via TOML.
        use crate::agent::tool::SideEffects;
        let c: Config = toml::from_str(
            "[[mcp.servers]]\n\
             name = \"code-index\"\n\
             url = \"http://127.0.0.1:7622/mcp\"\n\
             side_effects = \"read_only\"\n\
             tool_side_effects = { run_query = \"external\" }\n",
        )
        .expect("parse");
        let s = &c.mcp.servers[0];
        assert_eq!(s.side_effects, Some(SideEffects::ReadOnly));
        assert_eq!(
            s.tool_side_effects.get("run_query").copied(),
            Some(SideEffects::External)
        );
    }

    #[test]
    fn mu_no_recall_env_override_is_truthy_only() {
        // truthy values force-disable; everything else is a no-op
        for v in ["1", "true", "yes", "on", " true "] {
            assert!(Config::env_disables_recall(Some(v)), "{v:?} should disable");
        }
        for v in ["0", "false", "no", "off", "", "maybe"] {
            assert!(!Config::env_disables_recall(Some(v)), "{v:?} should not");
        }
        assert!(!Config::env_disables_recall(None));
    }

    #[test]
    fn mu_recall_bootloader_env_override_is_tristate() {
        // truthy forces on, falsy forces off, anything else defers (None)
        for v in ["1", "true", "yes", "on", " true "] {
            assert_eq!(
                Config::env_bootloader_override(Some(v)),
                Some(true),
                "{v:?} should force on"
            );
        }
        for v in ["0", "false", "no", "off", " 0 "] {
            assert_eq!(
                Config::env_bootloader_override(Some(v)),
                Some(false),
                "{v:?} should force off"
            );
        }
        for v in ["", "maybe", "2"] {
            assert_eq!(
                Config::env_bootloader_override(Some(v)),
                None,
                "{v:?} should defer to config"
            );
        }
        assert_eq!(Config::env_bootloader_override(None), None);
    }

    #[test]
    fn bootloader_defaults_off_with_canonical_text() {
        // The experiment's A condition: default config has the bootloader
        // OFF, so default sessions are byte-identical to today.
        let c = Config::default();
        assert!(!c.recall.bootloader);
        assert_eq!(c.recall.bootloader_text, None);
        // None override resolves to the operator-approved v1 wording.
        assert_eq!(c.bootloader_text(), DEFAULT_BOOTLOADER_TEXT);
        assert!(c.bootloader_text().starts_with("## Bootloader\n"));
    }

    #[test]
    fn bootloader_text_override_wins_over_default() {
        let mut c = Config::default();
        c.recall.bootloader_text = Some("custom preamble".to_string());
        assert_eq!(c.bootloader_text(), "custom preamble");
    }

    #[test]
    fn recall_section_parses_bootloader_fields() {
        let c: Config = toml::from_str(
            r#"
            [recall]
            enabled = true
            bootloader = true
            bootloader_text = "hi"
            "#,
        )
        .expect("parse");
        assert!(c.recall.bootloader);
        assert_eq!(c.recall.bootloader_text.as_deref(), Some("hi"));
        // Omitting the [recall] keys leaves the defaults (off / None).
        let d: Config = toml::from_str("[recall]\nenabled = true\n").expect("parse");
        assert!(!d.recall.bootloader);
        assert_eq!(d.recall.bootloader_text, None);
    }

    #[test]
    fn partial_toml_fills_in_defaults() {
        let toml_str = r#"
            [ui.tui]
            default_provider = "openrouter"
            default_model = "deepseek-chat"
        "#;
        let c: Config = toml::from_str(toml_str).expect("parse");
        // Specified fields use the TOML value.
        assert_eq!(c.ui.tui.default_provider, "openrouter");
        assert_eq!(c.ui.tui.default_model, "deepseek-chat");
        // Untouched fields stay at code defaults (mu-8bkf: now "heuristic").
        assert_eq!(c.compaction.default_policy, "heuristic");
    }

    #[test]
    fn round_trip_through_toml() {
        let mut c = Config::default();
        c.compaction.default_policy = "hash-and-summary".into();
        c.compaction.context_soft_limit = Some(100_000);
        c.compaction.judge.ranking = vec![
            JudgeRankingEntry {
                provider: "openrouter".into(),
                model: "deepseek-chat".into(),
                auth: "api_key".into(),
            },
            JudgeRankingEntry {
                provider: "anthropic".into(),
                model: "claude-haiku-4-5".into(),
                auth: "oauth".into(),
            },
        ];
        c.session.state_dir = Some(PathBuf::from("/tmp/mu-state"));
        c.providers.proxy.url = Some("http://127.0.0.1:3180".into());
        c.providers.proxy.use_for = vec!["anthropic".into()];

        let s = toml::to_string(&c).expect("serialize");
        let parsed: Config = toml::from_str(&s).expect("deserialize");
        assert_eq!(parsed, c);
    }

    #[test]
    fn load_missing_paths_returns_defaults_silently() {
        let nonexistent = std::env::temp_dir().join("definitely-not-here-mu-l1z.toml");
        let c = Config::load(&[&nonexistent]);
        assert_eq!(c, Config::default());
    }

    #[test]
    fn load_malformed_toml_warns_and_returns_defaults() {
        let dir = std::env::temp_dir().join(format!("mu-l1z-malformed-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "this is not valid toml ][[[").unwrap();
        let c = Config::load(&[&path]);
        assert_eq!(c, Config::default());
        // Cleanup
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_unknown_field_returns_defaults() {
        // Valid TOML but a schema-invalid field makes deny_unknown_fields reject
        // the WHOLE merged config. We still degrade to defaults in the default
        // (non-strict) mode — but loudly now (at-loud-config). This locks the
        // degrade behavior; the ERROR/stderr/strict-exit are side effects not
        // asserted here. The motivating real case was a config carrying a field
        // a schema change had (temporarily) dropped — same shape as this.
        let dir = std::env::temp_dir().join(format!("mu-loud-unknown-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "[session]\nno_such_field_xyz = 1\n").unwrap();
        let c = Config::load(&[&path]);
        assert_eq!(c, Config::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_tolerates_dialogue_section_owned_by_mu_dialogue() {
        // The operator config is SHARED with the mu-dialogue binary (mu#482).
        // mu-core must accept-and-ignore its [dialogue] section, NOT reject the
        // whole config — otherwise a real [providers]/[[mcp.servers]] config is
        // silently dropped to defaults. Regression for the mu#482 config-break.
        let dir = std::env::temp_dir().join(format!("mu-dialogue-tol-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(
            &path,
            "[dialogue.presence]\nenabled = true\netcd = [\"http://127.0.0.1:2379\"]\n\n[session]\ndefault_max_turns = 7\n",
        )
        .unwrap();
        let c = Config::load(&[&path]);
        // Config loaded (NOT dropped to defaults): the [session] value survived.
        assert_eq!(c.session.default_max_turns, Some(7));
        // The unowned [dialogue] section was retained as opaque passthrough.
        assert!(c.dialogue.is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_tolerates_irc_section_owned_by_mu_irc() {
        // Same contract as [dialogue]: the section belongs to another binary
        // (mu-irc), and its presence must not cost the daemon its config.
        let dir = std::env::temp_dir().join(format!("mu-irc-tol-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(
            &path,
            "[irc]\nserver = \"irc.example:6697\"\nnick = \"mu\"\n\n[session]\ndefault_max_turns = 7\n",
        )
        .unwrap();
        let c = Config::load(&[&path]);
        assert_eq!(c.session.default_max_turns, Some(7));
        let irc = c.irc.expect("[irc] is kept for mu-irc to read");
        assert_eq!(irc.get("nick").and_then(|v| v.as_str()), Some("mu"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_still_rejects_a_dialogue_typo() {
        // The passthrough is targeted to exactly `dialogue` — a near-miss typo
        // like [dialoge] is still an unknown field and must STILL reject the
        // config (deny_unknown_fields typo-safety preserved for everything but
        // the one section mu-core deliberately tolerates).
        let dir = std::env::temp_dir().join(format!("mu-dialogue-typo-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "[dialoge.presence]\nenabled = true\n").unwrap();
        // Rejected → degrades to defaults (same as any unknown section).
        assert_eq!(Config::load(&[&path]), Config::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_layers_overlay_in_order() {
        let dir = std::env::temp_dir().join(format!("mu-l1z-layered-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        // Layer 1 (site): sets compaction.default_policy + ui defaults.
        let site = dir.join("site.toml");
        std::fs::write(
            &site,
            r#"
[compaction]
default_policy = "heuristic"

[ui.tui]
default_provider = "openrouter"
default_model = "site/model"
"#,
        )
        .unwrap();

        // Layer 2 (operator): overrides compaction.default_policy +
        // ui.tui.default_model, leaves provider alone.
        let operator = dir.join("operator.toml");
        std::fs::write(
            &operator,
            r#"
[compaction]
default_policy = "hash-and-summary"

[ui.tui]
default_model = "operator/model"
"#,
        )
        .unwrap();

        let c = Config::load(&[&site, &operator]);
        // Operator wins where it specifies.
        assert_eq!(c.compaction.default_policy, "hash-and-summary");
        assert_eq!(c.ui.tui.default_model, "operator/model");
        // Site wins for fields operator didn't redefine.
        assert_eq!(c.ui.tui.default_provider, "openrouter");
        // Untouched stays at code default (None ⇒ per-model soft limit).
        assert_eq!(c.compaction.context_soft_limit, None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shipped_example_config_loads_cleanly() {
        // specs/example-config.toml is the operator-facing reference;
        // it must always parse cleanly through the current schema.
        // A test prevents the example drifting from the code (e.g.,
        // a field rename without an example update would break this).
        let example_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("specs")
            .join("example-config.toml");
        assert!(
            example_path.exists(),
            "expected shipped example config at {}",
            example_path.display()
        );
        let c = Config::load(&[&example_path]);
        // Spot-check that the example's fields landed on the struct.
        assert_eq!(c.compaction.default_policy, "heuristic");
        // The example leaves the global context_soft_limit override
        // commented out, so each session defers to its model's per-model
        // context_soft_limit.
        assert_eq!(c.compaction.context_soft_limit, None);
        assert_eq!(c.compaction.judge.output_mode, "index_keep");
        assert_eq!(c.compaction.judge.ranking.len(), 3);
        assert_eq!(c.compaction.judge.ranking[0].provider, "openrouter");
        assert_eq!(
            c.providers.anthropic_auth_ranking,
            vec!["oauth".to_string(), "api_key".to_string()]
        );
        assert!(c.session.persist_events_to_disk);
        assert_eq!(c.ui.tui.default_provider, "anthropic_api");
    }

    #[test]
    fn journal_defaults_fsync_always_queries_on() {
        // spec mu-046: absent [journal] section → fsync always,
        // journal_queries true — the durable-by-default posture.
        let c: Config = toml::from_str("").expect("empty TOML must parse");
        assert_eq!(c.journal.fsync, "always");
        assert!(c.journal.journal_queries);
        assert_eq!(c.journal.dir, None);
        assert_eq!(
            c.journal.fsync_policy(),
            crate::command_journal::FsyncPolicy::Always
        );
    }

    #[test]
    fn journal_toml_can_opt_out_of_fsync_and_set_dir() {
        let c: Config = toml::from_str(
            "[journal]\nfsync = \"never\"\njournal_queries = false\ndir = \"/tmp/mu-j\"\n",
        )
        .expect("parse");
        assert_eq!(
            c.journal.fsync_policy(),
            crate::command_journal::FsyncPolicy::Never
        );
        assert!(!c.journal.journal_queries);
        assert_eq!(c.journal.dir, Some(PathBuf::from("/tmp/mu-j")));
    }

    #[test]
    fn journal_fsync_typo_fails_durable_not_fast() {
        // An unrecognized fsync value must resolve to Always — the
        // misread-knob failure mode is "slower", never "commands lost".
        let c: Config = toml::from_str("[journal]\nfsync = \"nevr\"\n").expect("parse");
        assert_eq!(
            c.journal.fsync_policy(),
            crate::command_journal::FsyncPolicy::Always
        );
    }

    #[test]
    fn journal_queries_stays_on_when_section_present_but_key_omitted() {
        // The default_true guard, same trap as [recall].memory: a
        // [journal] section that sets another key but omits
        // journal_queries must not silently flip it off.
        let c: Config = toml::from_str("[journal]\nfsync = \"never\"\n").expect("parse");
        assert!(c.journal.journal_queries);
    }

    #[test]
    fn load_with_sources_lists_only_contributing_layers() {
        // spec mu-046 WP6: provenance records what was APPLIED —
        // "defaults" always first, then each file that was present and
        // parsed; missing and malformed files are absent.
        let dir = std::env::temp_dir().join(format!("mu-046-sources-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let present = dir.join("present.toml");
        std::fs::write(&present, "[recall]\nenabled = false\n").unwrap();
        let missing = dir.join("never-written.toml");
        let malformed = dir.join("malformed.toml");
        std::fs::write(&malformed, "not toml ][[[").unwrap();

        let (c, sources) = Config::load_with_sources(&[&present, &missing, &malformed]);
        assert!(!c.recall.enabled, "the present layer applied");
        assert_eq!(
            sources,
            vec!["defaults".to_string(), present.display().to_string()],
            "only defaults + the contributing file are listed"
        );

        // No paths at all: pure defaults.
        let (_, sources) = Config::load_with_sources::<&Path>(&[]);
        assert_eq!(sources, vec!["defaults".to_string()]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn redact_config_strips_auth_tokens() {
        // spec mu-046 INV-6: serialize a config carrying a live token,
        // redact, and assert the token bytes are absent from the
        // serialized output — the same check the boot test (WP6) runs
        // against raw journal bytes.
        let c = Config {
            auth: AuthConfig::Bearer {
                tokens: vec!["super-secret-bearer-token".to_string()],
            },
            ..Default::default()
        };
        let mut v = serde_json::to_value(&c).expect("config serializes");
        redact_config(&mut v);
        let bytes = serde_json::to_string(&v).expect("redacted value serializes");
        assert!(
            !bytes.contains("super-secret-bearer-token"),
            "token leaked through redaction: {bytes}"
        );
        assert!(bytes.contains("[REDACTED]"), "expected marker: {bytes}");
        // Non-secret fields survive: the shape stays legible.
        assert!(bytes.contains("compaction"), "shape lost: {bytes}");
    }

    #[test]
    fn redact_config_strips_denylisted_keys_at_any_depth() {
        let mut v = serde_json::json!({
            "providers": {
                "nested": { "api_key": "sk-live-123", "API_KEY": "sk-live-456" },
                "list": [ { "secret": "hush" }, { "model": "ok" } ],
            },
            "model": "claude-haiku-4-5",
        });
        redact_config(&mut v);
        let bytes = serde_json::to_string(&v).expect("serializes");
        assert!(!bytes.contains("sk-live-123"), "{bytes}");
        assert!(!bytes.contains("sk-live-456"), "case-insensitive: {bytes}");
        assert!(!bytes.contains("hush"), "arrays recursed: {bytes}");
        assert!(
            bytes.contains("claude-haiku-4-5"),
            "non-secret kept: {bytes}"
        );
    }

    #[test]
    fn auth_config_debug_redacts_tokens() {
        let cfg = AuthConfig::Bearer {
            tokens: vec!["super-secret-token".to_string(), "another".to_string()],
        };
        let s = format!("{cfg:?}");
        assert!(
            !s.contains("super-secret-token"),
            "token leaked in Debug output: {s}",
        );
        assert!(!s.contains("another"), "token leaked in Debug output: {s}",);
        assert!(s.contains("REDACTED"), "expected REDACTED marker: {s}");
        assert!(s.contains("2 entries"), "expected entry count: {s}");
    }

    #[test]
    fn load_array_replace_not_append() {
        // The judge.ranking array should be REPLACED by a later
        // layer, not concatenated. Operators editing their config
        // expect to wholesale redefine; concatenation would surprise.
        let dir = std::env::temp_dir().join(format!("mu-l1z-arrays-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let site = dir.join("site.toml");
        std::fs::write(
            &site,
            r#"
[[compaction.judge.ranking]]
provider = "anthropic"
model = "claude-haiku-4-5"
auth = "oauth"

[[compaction.judge.ranking]]
provider = "anthropic"
model = "claude-haiku-4-5"
auth = "api_key"
"#,
        )
        .unwrap();

        let operator = dir.join("operator.toml");
        std::fs::write(
            &operator,
            r#"
[[compaction.judge.ranking]]
provider = "openrouter"
model = "deepseek-chat"
auth = "api_key"
"#,
        )
        .unwrap();

        let c = Config::load(&[&site, &operator]);
        // Operator's single entry wholesale replaced site's two.
        assert_eq!(c.compaction.judge.ranking.len(), 1);
        assert_eq!(c.compaction.judge.ranking[0].provider, "openrouter");

        let _ = std::fs::remove_dir_all(&dir);
    }
    /// The strict runner loader: entries are read and merged like the rest
    /// of the config, and any error in them (or a layer it cannot parse) is
    /// an `Err` naming the fault, never a silent "no runners".
    #[test]
    fn runner_tools_load_strictly() {
        let dir = std::env::temp_dir().join(format!(
            "mu-runner-strict-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let write = |name: &str, body: &str| {
            let p = dir.join(name);
            std::fs::write(&p, body).expect("write layer");
            p
        };
        let entry = "[[tools.runner]]\nname = \"infra_recon\"\ndescription = \"d\"\n\
                     grant = \"g\"\nrunner = \"/r\"\n";
        let good = write("good.toml", entry);
        let none = write("none.toml", "[recall]\nenabled = true\n");
        let missing_grant = write(
            "missing.toml",
            "[[tools.runner]]\nname = \"x\"\ndescription = \"d\"\nrunner = \"/r\"\n",
        );
        let unknown_key = write("unknown.toml", &format!("{entry}env = [\"NOPE\"]\n"));
        let not_toml = write("bad.toml", "[[tools.runner\n");

        let got = Config::load_runner_tools(&[&good]).expect("valid");
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].name, "infra_recon");
        assert!(Config::load_runner_tools(&[&none])
            .expect("no section")
            .is_empty());
        assert!(Config::load_runner_tools(&[dir.join("absent.toml")])
            .expect("absent file")
            .is_empty());
        let err = Config::load_runner_tools(&[&missing_grant]).expect_err("missing grant");
        assert!(err.contains("[tools]") && err.contains("grant"), "{err}");
        assert!(Config::load_runner_tools(&[&unknown_key]).is_err());
        let err = Config::load_runner_tools(&[&good, &not_toml]).expect_err("bad layer");
        assert!(err.contains("bad.toml"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The `[[tools.runner]]` section composes with the rest of the config;
    /// an absent section is no runners.
    #[test]
    fn tools_runner_section_parses() {
        let c: Config = toml::from_str(
            "[[tools.runner]]\nname = \"infra_recon\"\ndescription = \"Inventory.\"\n\
             grant = \"infra.scout.readonly\"\nrunner = \"/srv/infra/run.sh\"\n",
        )
        .expect("parse runner section");
        assert_eq!(c.tools.runner.len(), 1);
        assert_eq!(c.tools.runner[0].name, "infra_recon");
        let empty: Config = toml::from_str("").expect("empty");
        assert!(empty.tools.runner.is_empty());
    }

    #[test]
    fn runner_tool_config_parses_with_defaults() {
        let r: RunnerToolConfig = toml::from_str(
            "name = \"infra_recon\"\ndescription = \"Inventory.\"\n\
             grant = \"infra.scout.readonly\"\nrunner = \"/srv/infra/run.sh\"\n\
             command = [\"scripts/recon.py\"]\n",
        )
        .expect("parse runner entry");
        assert_eq!(r.name, "infra_recon");
        assert_eq!(r.grant, "infra.scout.readonly");
        assert_eq!(r.timeout_secs, 900);
        assert_eq!(r.max_output_bytes, 256 * 1024);
        assert_eq!(r.capture_grace_secs, 2);
        assert!(!r.allow_args);
        assert!(r.env_passthrough.is_empty());
        assert_eq!(r.side_effects, crate::agent::tool::SideEffects::External);
        assert_eq!(r.permission, crate::agent::tool::PermissionLevel::Allow);
        // Unknown keys fail the entry (deny_unknown_fields).
        assert!(toml::from_str::<RunnerToolConfig>(
            "name = \"x\"\ndescription = \"d\"\ngrant = \"g\"\nrunner = \"/r\"\nenv = [\"NOPE\"]\n"
        )
        .is_err());
    }
}

#[cfg(test)]
mod describe_toml_error_tests {
    use super::*;

    #[test]
    fn a_parse_error_gives_the_position_not_the_line() {
        let text = "[mesh]\nissuer_key = \"abcdefsecretsecret\n";
        let e = text.parse::<toml::Value>().unwrap_err();
        let d = describe_toml_error(&e, Some(text));
        assert!(d.starts_with("line 2, column"), "{d}");
        assert!(!d.contains("secretsecret"), "{d}");
    }

    #[test]
    fn a_type_error_does_not_quote_the_value() {
        let v: toml::Value = "[mesh]\nenabled = \"tokensecret\"\n".parse().unwrap();
        let e = v.try_into::<Config>().unwrap_err();
        let d = describe_toml_error(&e, None);
        assert!(!d.contains("tokensecret"), "{d}");
    }

    #[test]
    fn an_embedded_quote_does_not_end_the_blanking() {
        let d = blank_quoted(r#"invalid type: string "LEFT\"RIGHTSECRET", expected a boolean"#);
        assert_eq!(d, r#"invalid type: string "…", expected a boolean"#);
        assert_eq!(blank_quoted(r#"a "x\\" b "y""#), r#"a "…" b "…""#);
        assert_eq!(blank_quoted(r#"open "tail"#), r#"open "…"#);
        // Through the real error: a TOML value with an embedded quote.
        let v: toml::Value = "[mesh]\nenabled = 'LEFT\"RIGHTSECRET'\n".parse().unwrap();
        let e = v.try_into::<Config>().unwrap_err();
        let d = describe_toml_error(&e, None);
        assert!(!d.contains("RIGHTSECRET"), "{d}");
    }

    #[test]
    fn quiet_load_reports_drops_without_exiting() {
        let dir = std::env::temp_dir().join(format!("mu-quiet-load-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bad = dir.join("bad.toml");
        std::fs::write(&bad, "[mesh]\nissuer_key = \"abcdefsecretsecret\n").unwrap();
        let (c, sources, drops) = Config::load_with_sources_quiet(std::slice::from_ref(&bad));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(c, Config::default());
        assert_eq!(sources, vec!["defaults".to_string()]);
        assert_eq!(drops.len(), 1);
        assert_eq!(drops[0].what_dropped, "that file");
        assert!(!drops[0].detail.contains("secretsecret"), "{:?}", drops[0]);
    }

    #[test]
    fn the_strict_runner_loader_does_not_quote_the_line() {
        let dir = std::env::temp_dir().join(format!("mu-runner-load-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bad = dir.join("bad.toml");
        std::fs::write(&bad, "[mesh]\nissuer_key = \"abcdefsecretsecret\n").unwrap();
        let err = Config::load_runner_tools(std::slice::from_ref(&bad)).unwrap_err();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(err.contains("line 2, column"), "{err}");
        assert!(!err.contains("secretsecret"), "{err}");
    }
}
