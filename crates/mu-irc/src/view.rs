//! The status view: what the registry looks like as lines of chat.
//!
//! Pure functions over registry data, so the wording and the choice of what
//! is worth a line are tested without a server. Which sessions are listed,
//! and in what order, is `registry::live_view`, the rule `mu live-sessions`
//! uses; only the line's shape differs, because a phone does not have 160
//! columns.

use std::collections::{HashMap, HashSet};

use mu_coding::serve::registry::{
    entry_key, is_one_shot, live_view, parent_key, Listed, Registry, SessionChange, SessionEntry,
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
    let (mut lines, notes) = list_parts(reg, all, now_ms);
    lines.extend(notes);
    lines
}

/// [`list_lines`] in two parts, for a caller that cuts a long list: the
/// session lines (or the line saying there are none), and the notes about
/// what the list leaves out, which must survive the cut.
pub fn list_parts(reg: &Registry, all: bool, now_ms: u64) -> (Vec<String>, Vec<String>) {
    let view = live_view(reg, all);
    let mut sessions: Vec<String> = Vec::new();
    if view.listed.is_empty() {
        sessions.push("no live sessions".to_string());
    }
    sessions.extend(view.listed.iter().map(|l| session_line(l, now_ms)));
    let mut lines: Vec<String> = Vec::new();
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
    (sessions, lines)
}

/// Follows `mu_sessions` and says which changes are worth a line to the
/// operator: a session appearing, one starting to wait on them, one failing,
/// and one ending. Every heartbeat rewrites every key, and a session goes
/// working and idle each turn; neither is reported.
///
/// The sessions followed are the ones `list` shows, by `live_view`'s rule: a
/// one-shot `mu ask` session is not followed, and neither is a worker while
/// its parent is live. A worker whose parent is gone is listed, so it is
/// followed from then on.
#[derive(Debug, Default)]
pub struct Tracker {
    /// Every readable session by registry key, followed or not: whether a
    /// worker is followed depends on whether its parent is among them.
    seen: HashMap<String, Seen>,
    /// Keys already reported unreadable, so a bad entry is one line and not
    /// one per heartbeat.
    unreadable: HashSet<String>,
}

#[derive(Debug)]
struct Seen {
    class: Class,
    /// What to call the session once its entry is gone.
    label: String,
    /// The parent's registry key, for a worker.
    parent: Option<String>,
    one_shot: bool,
}

impl Seen {
    fn of(s: &SessionEntry) -> Self {
        Self {
            class: class(s.info.status),
            label: label(s, None),
            parent: parent_key(s),
            one_shot: is_one_shot(s),
        }
    }
}

impl Tracker {
    /// Start from what is live now. Nothing here is news.
    pub fn seeded(reg: &Registry) -> Self {
        Self {
            seen: reg
                .sessions
                .iter()
                .map(|s| (entry_key(s), Seen::of(s)))
                .collect(),
            unreadable: HashSet::new(),
        }
    }

    /// Whether `list` shows this session on a line of its own. This is
    /// `live_view`'s rule: a worker folds into a live parent first, and only
    /// then is a one-shot hidden.
    fn followed(&self, s: &Seen) -> bool {
        let folded = s.parent.as_ref().is_some_and(|p| self.seen.contains_key(p));
        !folded && !s.one_shot
    }

    /// Apply one change. Each line returned is one the operator should hear.
    pub fn on_change(&mut self, change: &SessionChange, now_ms: u64) -> Vec<String> {
        match change {
            SessionChange::Put(key, s) => {
                self.unreadable.remove(key);
                let now = Seen::of(s);
                // `Some(class)` when it was already followed; `existed` also
                // covers a session that was there but folded or hidden.
                let before = self.seen.get(key).map(|b| (self.followed(b), b.class));
                let follow = self.followed(&now);
                let class_now = now.class;
                self.seen.insert(key.clone(), now);
                if !follow {
                    return Vec::new();
                }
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
                let acts = matches!(class_now, Class::Waiting | Class::Errored);
                match before {
                    None => vec![format!("new: {}", line())],
                    Some((true, b)) if b != class_now && acts => vec![line()],
                    // Listed only now (its parent went between two writes).
                    Some((false, _)) if acts => vec![line()],
                    Some(_) => Vec::new(),
                }
            }
            // A delete's marker ages out later as a second `Gone` for the
            // same key; by then the key is no longer seen.
            SessionChange::Gone(key) => {
                self.unreadable.remove(key);
                let Some(gone) = self.seen.get(key) else {
                    return Vec::new();
                };
                let mut lines = Vec::new();
                if self.followed(gone) {
                    lines.push(format!("ended: {} | {key}", gone.label));
                }
                lines.extend(self.forget(key, "its parent ended"));
                lines
            }
            // An entry that stops parsing is not in a registry read any
            // more, so `list` no longer folds its workers into it; the
            // tracker must not either.
            SessionChange::Unreadable(key, e) => {
                let mut lines = Vec::new();
                if self.unreadable.insert(key.clone()) {
                    lines.push(one_line(&format!("(unreadable registry entry {key}: {e})")));
                }
                lines.extend(self.forget(key, "its parent cannot be read"));
                lines
            }
        }
    }

    /// Stop counting `key` as live. Its workers are listed from here on; one
    /// that is waiting or failed is said now, since nothing later would.
    fn forget(&mut self, key: &String, why: &str) -> Vec<String> {
        if self.seen.remove(key).is_none() {
            return Vec::new();
        }
        let mut orphans: Vec<(&String, &Seen)> = self
            .seen
            .iter()
            .filter(|(_, w)| w.parent.as_ref() == Some(key) && self.followed(w))
            .filter(|(_, w)| matches!(w.class, Class::Waiting | Class::Errored))
            .collect();
        orphans.sort_by_key(|(k, _)| k.as_str());
        orphans
            .into_iter()
            .map(|(k, w)| format!("{} {} | {why} | {k}", class_word(w.class), w.label))
            .collect()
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

    /// The single line a change produced, if any.
    fn one(mut lines: Vec<String>) -> Option<String> {
        assert!(lines.len() <= 1, "more than one line: {lines:?}");
        lines.pop()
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
        let say = |t: &mut Tracker, c: SessionChange| one(t.on_change(&c, 1_000));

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
        // purge says nothing.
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
        assert_eq!(say(&mut t, SessionChange::Gone("d1.a".into())), None);
    }

    #[test]
    fn a_worker_is_followed_exactly_when_list_shows_it() {
        let worker = |status: &str| {
            entry(
                "w",
                status,
                serde_json::json!({"parent_session_id": "p", "cwd": "/w/mu"}),
            )
        };
        let listed = |sessions: Vec<SessionEntry>| {
            let reg = Registry {
                daemons: vec![],
                sessions,
                unreadable: vec![],
            };
            list_lines(&reg, false, 1_000).join("\n")
        };
        let say = |t: &mut Tracker, c: SessionChange| t.on_change(&c, 1_000);

        // Parent live: the list folds the worker, and the tracker is silent.
        let both = vec![entry("p", "idle", serde_json::json!({})), worker("idle")];
        assert!(!listed(both.clone()).contains("d1.w"));
        let mut t = Tracker::seeded(&Registry {
            daemons: vec![],
            sessions: both,
            unreadable: vec![],
        });
        assert!(say(&mut t, put(worker("awaiting_input_required"))).is_empty());

        // The parent ends while the worker waits: both are said, because
        // the list shows the worker from here on.
        assert!(listed(vec![worker("awaiting_input_required")]).contains("d1.w"));
        assert_eq!(
            say(&mut t, SessionChange::Gone("d1.p".into())),
            [
                "ended: ?: (no prompt yet) | d1.p",
                "WAITING mu: (no prompt yet) | its parent ended | d1.w"
            ]
        );
        // From then on it is followed like any other session.
        assert!(say(&mut t, put(worker("idle"))).is_empty());
        let lines = say(&mut t, put(worker("errored")));
        assert!(
            lines.len() == 1 && lines[0].starts_with("error "),
            "{lines:?}"
        );
        assert_eq!(
            say(&mut t, SessionChange::Gone("d1.w".into())),
            ["ended: mu: (no prompt yet) | d1.w"]
        );

        // A worker that appears with no live parent is new, as in the list;
        // when its parent turns up it folds, and its end is then not news.
        let mut t = Tracker::default();
        let lines = say(&mut t, put(worker("asking")));
        assert!(
            lines.len() == 1 && lines[0].starts_with("new: working "),
            "{lines:?}"
        );
        assert_eq!(
            say(&mut t, put(entry("p", "idle", serde_json::json!({})))).len(),
            1,
            "the parent is new"
        );
        assert!(say(&mut t, put(worker("awaiting_input_required"))).is_empty());
        assert!(say(&mut t, SessionChange::Gone("d1.w".into())).is_empty());
    }

    #[test]
    fn a_parent_that_stops_parsing_no_longer_hides_its_workers() {
        let worker =
            |status: &str| entry("w", status, serde_json::json!({"parent_session_id": "p"}));
        let mut t = Tracker::seeded(&Registry {
            daemons: vec![],
            sessions: vec![entry("p", "idle", serde_json::json!({})), worker("errored")],
            unreadable: vec![],
        });
        let bad = SessionChange::Unreadable("d1.p".into(), "bad".into());
        assert_eq!(
            t.on_change(&bad, 0),
            [
                "(unreadable registry entry d1.p: bad)",
                "error ?: (no prompt yet) | its parent cannot be read | d1.w"
            ]
        );
        assert!(t.on_change(&bad, 0).is_empty(), "said once");
        // The worker is followed now, as `list` shows it.
        assert!(t.on_change(&put(worker("idle")), 0).is_empty());
        assert_eq!(
            t.on_change(&put(worker("awaiting_input_required")), 0)
                .len(),
            1
        );
        // The parent reads again: it is new, and the worker folds back.
        assert_eq!(
            t.on_change(&put(entry("p", "idle", serde_json::json!({}))), 0)
                .len(),
            1
        );
        assert!(t.on_change(&put(worker("errored")), 0).is_empty());
    }

    #[test]
    fn an_unreadable_entry_is_reported_once_until_it_reads_again() {
        let mut t = Tracker::default();
        let bad = || SessionChange::Unreadable("d1.x".into(), "missing field\n`model`".into());
        let line = one(t.on_change(&bad(), 0)).expect("reported");
        assert!(line.contains("d1.x") && !line.contains('\n'), "{line}");
        assert!(t.on_change(&bad(), 0).is_empty());
        // It parses again (announced as new), then breaks again: news again.
        assert_eq!(
            t.on_change(&put(entry("x", "idle", serde_json::json!({}))), 0)
                .len(),
            1
        );
        assert_eq!(t.on_change(&bad(), 0).len(), 1);
    }
}
