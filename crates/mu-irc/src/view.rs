//! The status view: what the registry looks like as lines of chat.
//!
//! Pure functions over registry data, so the wording and the choice of what
//! is worth a line are tested without a server. Which sessions are listed,
//! and in what order, is `registry::live_view`, the rule `mu live-sessions`
//! uses; only the line's shape differs, because a phone does not have 160
//! columns.

use std::collections::{HashMap, HashSet};

use mu_coding::serve::registry::{
    entry_key, is_one_shot, live_view, Listed, Registry, SessionChange, SessionEntry,
};
use mu_core::protocol::SessionStatusSummary as Status;

/// How much of "what the session is doing" a line carries.
const WHAT_CHARS: usize = 60;

/// What a person acts on. A session moves between working and idle every
/// turn; only the other two are worth interrupting someone for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    Waiting,
    Working,
    Errored,
    Idle,
}

fn class(s: Status) -> Class {
    match s {
        Status::AwaitingInputRequired => Class::Waiting,
        Status::Asking | Status::Streaming | Status::ToolExecuting => Class::Working,
        Status::Errored => Class::Errored,
        Status::Done | Status::Idle => Class::Idle,
    }
}

fn class_word(c: Class) -> &'static str {
    match c {
        Class::Waiting => "WAITING",
        Class::Working => "working",
        Class::Errored => "error",
        Class::Idle => "idle",
    }
}

/// Registry text reaches IRC as one line: anything that could end the line
/// or is not printable becomes a space.
fn one_line(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

fn clip(s: String, max: usize) -> String {
    if s.chars().count() > max {
        format!("{}…", s.chars().take(max - 1).collect::<String>())
    } else {
        s
    }
}

/// Where a session runs and what it is for: the working directory's last
/// part, then the role and the start of the first prompt.
fn label(s: &SessionEntry, host: Option<&str>) -> String {
    let place = s
        .cwd
        .as_deref()
        .and_then(|c| std::path::Path::new(c).file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "?".to_string());
    let place = match host {
        Some(h) => format!("{h}:{place}"),
        None => place,
    };
    let what = match (&s.role, &s.first_prompt) {
        (Some(r), Some(p)) => format!("[{r}] {p}"),
        (Some(r), None) => format!("[{r}]"),
        (None, Some(p)) => p.clone(),
        (None, None) => "(no prompt yet)".to_string(),
    };
    one_line(&format!("{place}: {}", clip(what, WHAT_CHARS)))
}

fn ago(now_ms: u64, then_ms: u64) -> String {
    let secs = now_ms.saturating_sub(then_ms) / 1000;
    if secs < 120 {
        format!("{secs}s")
    } else if secs < 7200 {
        format!("{}m", secs / 60)
    } else {
        format!("{}h", secs / 3600)
    }
}

/// One session on one line: status, where and what, then model, time since
/// it last did anything, cost, folded workers, and its registry key.
pub fn session_line(l: &Listed<'_>, now_ms: u64) -> String {
    let s = l.entry;
    let cost = s
        .info
        .cost_usd
        .map(|c| format!("${c:.2}"))
        .unwrap_or_else(|| "$?".to_string());
    let workers = match l.workers {
        0 => String::new(),
        n => format!(" | +{n} workers"),
    };
    format!(
        "{status} {label} | {model} | {ago} ago | {cost}{workers} | {key}",
        status = class_word(class(s.info.status)),
        label = label(s, l.host),
        model = one_line(&s.info.model),
        ago = ago(now_ms, s.info.last_activity_unix_ms),
        key = entry_key(s),
    )
}

/// The answer to `list`: one line per listed session, or a line saying there
/// are none; entries that would not parse and hidden one-shots are counted
/// rather than dropped.
pub fn list_lines(reg: &Registry, all: bool, now_ms: u64) -> Vec<String> {
    let view = live_view(reg, all);
    let mut lines: Vec<String> = Vec::new();
    if view.listed.is_empty() {
        lines.push("no live sessions".to_string());
    }
    lines.extend(view.listed.iter().map(|l| session_line(l, now_ms)));
    if view.hidden_one_shots > 0 {
        lines.push(format!(
            "({} one-shot `mu ask` sessions hidden; `list all` shows them)",
            view.hidden_one_shots
        ));
    }
    if !reg.unreadable.is_empty() {
        lines.push(format!(
            "({} registry entries could not be read; `mu live-sessions` names them)",
            reg.unreadable.len()
        ));
    }
    lines
}

/// Follows `mu_sessions` and says which changes are worth a line to the
/// operator: a session appearing, one starting to wait on them, one failing,
/// and one ending. Every heartbeat rewrites every key, and a session goes
/// working and idle each turn; neither is reported.
///
/// Workers and one-shot `mu ask` sessions are not followed, as they are not
/// listed.
#[derive(Debug, Default)]
pub struct Tracker {
    /// Followed sessions by registry key: their class, and the label to name
    /// them by when they end (the entry is gone by then).
    known: HashMap<String, (Class, String)>,
    /// Keys already reported unreadable, so a bad entry is one line and not
    /// one per heartbeat.
    unreadable: HashSet<String>,
}

fn followed(s: &SessionEntry) -> bool {
    s.info.parent_session_id.is_none() && !is_one_shot(s)
}

impl Tracker {
    /// Start from what is live now. Nothing here is news.
    pub fn seeded(reg: &Registry) -> Self {
        let known = reg
            .sessions
            .iter()
            .filter(|s| followed(s))
            .map(|s| (entry_key(s), (class(s.info.status), label(s, None))))
            .collect();
        Self {
            known,
            unreadable: HashSet::new(),
        }
    }

    /// Apply one change. `Some(line)` when the operator should hear of it.
    pub fn on_change(&mut self, change: &SessionChange, now_ms: u64) -> Option<String> {
        match change {
            SessionChange::Put(key, s) => {
                self.unreadable.remove(key);
                if !followed(s) {
                    return None;
                }
                let now = class(s.info.status);
                let before = self
                    .known
                    .insert(key.clone(), (now, label(s, None)))
                    .map(|(c, _)| c);
                let line = || {
                    session_line(
                        &Listed {
                            entry: s,
                            host: None,
                            workers: 0,
                        },
                        now_ms,
                    )
                };
                match before {
                    None => Some(format!("new: {}", line())),
                    Some(b) if b != now && matches!(now, Class::Waiting | Class::Errored) => {
                        Some(line())
                    }
                    Some(_) => None,
                }
            }
            // A delete's marker ages out later as a second `Gone` for the
            // same key; by then the key is no longer known.
            SessionChange::Gone(key) => {
                self.unreadable.remove(key);
                self.known
                    .remove(key)
                    .map(|(_, label)| format!("ended: {label} | {key}"))
            }
            SessionChange::Unreadable(key, e) => self
                .unreadable
                .insert(key.clone())
                .then(|| one_line(&format!("(unreadable registry entry {key}: {e})"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(session: &str, status: &str, extra: serde_json::Value) -> SessionEntry {
        let mut v = serde_json::json!({
            "session_id": session, "daemon_id": "d1", "is_remote": false,
            "provider_kind": "p", "model": "big-model", "status": status,
            "started_at_unix_ms": 0, "last_activity_unix_ms": 1_000,
            "ask_count": 0, "tool_call_count": 0,
        });
        for (k, val) in extra.as_object().expect("an object") {
            v[k] = val.clone();
        }
        serde_json::from_value(v).expect("a SessionEntry")
    }

    fn put(e: SessionEntry) -> SessionChange {
        SessionChange::Put(entry_key(&e), Box::new(e))
    }

    #[test]
    fn a_session_line_says_status_place_what_model_age_cost_and_key() {
        let e = entry(
            "s1",
            "awaiting_input_required",
            serde_json::json!({
                "cwd": "/home/x/src/mu", "role": "coding",
                "first_prompt": "fix the parser", "cost_usd": 0.25,
            }),
        );
        let l = Listed {
            entry: &e,
            host: Some("alpha"),
            workers: 2,
        };
        assert_eq!(
            session_line(&l, 181_000),
            "WAITING alpha:mu: [coding] fix the parser | big-model | 3m ago | $0.25 | +2 workers \
             | d1.s1"
        );
        let bare = entry("s2", "idle", serde_json::json!({}));
        let l = Listed {
            entry: &bare,
            host: None,
            workers: 0,
        };
        assert_eq!(
            session_line(&l, 6_000),
            "idle ?: (no prompt yet) | big-model | 5s ago | $? | d1.s2"
        );
    }

    #[test]
    fn a_line_never_carries_a_line_break_and_a_long_prompt_is_clipped() {
        let e = entry(
            "s1",
            "idle",
            serde_json::json!({
                "cwd": "/w/mu", "first_prompt": format!("a\r\nPRIVMSG #x :b{}", "z".repeat(80)),
            }),
        );
        let line = session_line(
            &Listed {
                entry: &e,
                host: None,
                workers: 0,
            },
            1_000,
        );
        assert!(!line.contains(['\r', '\n']), "{line}");
        assert!(line.contains("a  PRIVMSG #x :b"));
        assert!(line.contains('…'));
        assert!(line.chars().count() < 120, "{line}");
    }

    #[test]
    fn list_lines_orders_counts_what_is_hidden_and_says_when_empty() {
        let reg = Registry {
            daemons: vec![],
            sessions: vec![
                entry("idle", "idle", serde_json::json!({})),
                entry("waits", "awaiting_input_required", serde_json::json!({})),
                entry("ask", "asking", serde_json::json!({"client": "mu ask"})),
            ],
            unreadable: vec!["mu_sessions d9.x: bad".into()],
        };
        let lines = list_lines(&reg, false, 1_000);
        assert_eq!(lines.len(), 4, "{lines:?}");
        assert!(lines[0].starts_with("WAITING ") && lines[0].ends_with("d1.waits"));
        assert!(lines[1].starts_with("idle ") && lines[1].ends_with("d1.idle"));
        assert!(lines[2].starts_with("(1 one-shot"));
        assert!(lines[3].starts_with("(1 registry entries could not be read"));
        assert_eq!(
            list_lines(&reg, true, 1_000).len(),
            4,
            "all three, one note"
        );

        assert_eq!(
            list_lines(&Registry::default(), false, 0),
            ["no live sessions"]
        );
    }

    #[test]
    fn the_tracker_reports_new_waiting_failed_and_ended_and_nothing_else() {
        let reg = Registry {
            daemons: vec![],
            sessions: vec![entry("old", "idle", serde_json::json!({"cwd": "/w/mu"}))],
            unreadable: vec![],
        };
        let mut t = Tracker::seeded(&reg);
        let say = |t: &mut Tracker, c: SessionChange| t.on_change(&c, 1_000);

        // What was live at the start is not news, and neither is a heartbeat.
        assert_eq!(
            say(&mut t, put(entry("old", "idle", serde_json::json!({})))),
            None
        );
        // Working and back to idle: a turn, not news.
        assert_eq!(
            say(
                &mut t,
                put(entry("old", "streaming", serde_json::json!({})))
            ),
            None
        );
        assert_eq!(
            say(&mut t, put(entry("old", "idle", serde_json::json!({})))),
            None
        );
        // Waiting on the operator is, once.
        let waiting = || entry("old", "awaiting_input_required", serde_json::json!({}));
        let line = say(&mut t, put(waiting())).expect("waiting is news");
        assert!(line.starts_with("WAITING "), "{line}");
        assert_eq!(
            say(&mut t, put(waiting())),
            None,
            "the heartbeat repeats it"
        );
        // So is failing.
        let line = say(&mut t, put(entry("old", "errored", serde_json::json!({})))).unwrap();
        assert!(line.starts_with("error "), "{line}");

        // A new session is announced; a worker and a one-shot are not.
        let line = say(&mut t, put(entry("fresh", "asking", serde_json::json!({})))).unwrap();
        assert!(
            line.starts_with("new: working ") && line.ends_with("d1.fresh"),
            "{line}"
        );
        assert_eq!(
            say(
                &mut t,
                put(entry(
                    "w",
                    "asking",
                    serde_json::json!({"parent_session_id": "fresh"})
                ))
            ),
            None
        );
        assert_eq!(
            say(
                &mut t,
                put(entry(
                    "a",
                    "asking",
                    serde_json::json!({"client": "mu ask"})
                ))
            ),
            None
        );

        // Ending names the session by what it was, once; the marker's later
        // purge, and sessions never followed, say nothing.
        let fresh = put(entry(
            "fresh",
            "idle",
            serde_json::json!({"cwd": "/w/mu", "first_prompt": "tidy"}),
        ));
        assert_eq!(say(&mut t, fresh), None);
        assert_eq!(
            say(&mut t, SessionChange::Gone("d1.fresh".into())).as_deref(),
            Some("ended: mu: tidy | d1.fresh")
        );
        assert_eq!(say(&mut t, SessionChange::Gone("d1.fresh".into())), None);
        assert_eq!(say(&mut t, SessionChange::Gone("d1.w".into())), None);
    }

    #[test]
    fn an_unreadable_entry_is_reported_once_until_it_reads_again() {
        let mut t = Tracker::default();
        let bad = || SessionChange::Unreadable("d1.x".into(), "missing field\n`model`".into());
        let line = t.on_change(&bad(), 0).expect("reported");
        assert!(line.contains("d1.x") && !line.contains('\n'), "{line}");
        assert_eq!(t.on_change(&bad(), 0), None);
        // It parses again (announced as new), then breaks again: news again.
        assert!(t
            .on_change(&put(entry("x", "idle", serde_json::json!({}))), 0)
            .is_some());
        assert!(t.on_change(&bad(), 0).is_some());
    }
}
