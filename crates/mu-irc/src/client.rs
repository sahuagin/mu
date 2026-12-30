//! The connection: register, answer the operator, tell them what changed.
//!
//! [`serve_connection`] is one connection's life and takes the connection as a
//! value, so tests drive it over an in-memory stream with a scripted server.
//! [`run`] keeps one up: connect, serve, wait, again.
//!
//! **Who is answered.** A query is answered only when the server's
//! `account-tag` on it names `[irc] operator`. A nick proves nothing, and a
//! server that did not grant `account-tag` leaves nobody answerable; both are
//! said to the sender (once each) and logged.
//!
//! **Who is told unprompted.** Changes go to the nick the operator last spoke
//! from on this connection, and only while the server's `MONITOR` says that
//! nick is still online: when it goes offline or is renamed, somebody else
//! could take it, so updates stop until the operator speaks again. A server
//! without `MONITOR` gets no unprompted lines at all, and `help` says so.

use std::collections::HashSet;
use std::future::Future;

use anyhow::{anyhow, Result};
use futures::{Stream, StreamExt};
use mu_coding::serve::registry::{Registry, RegistryReader, SessionChange};
use mu_irc_core::adapter::{IrcMessage, Registration, SystemClock, Transport};
use mu_irc_core::casemap::fold_nick;
use mu_irc_core::framing::{frame_notice, frame_privmsg, FrameParams};
use mu_irc_core::transport::{self, Connection, FromServer, LineWriter, SendError};
use tracing::{error, info, warn};

use crate::config::Settings;
use crate::view::{list_lines, Tracker};

/// The most lines one `list` sends. The rest are counted on a last line: a
/// phone cannot use more, and a server throttles a client that floods.
const MAX_LIST_LINES: usize = 40;
/// How many distinct strangers are told they are not answered, per
/// connection. Past it they are ignored, so a crowd cannot make this client
/// flood itself off the server.
const MAX_REFUSALS: usize = 64;

/// Where the fleet registry is read from. [`RegistryReader`] in production; a
/// fixed value in tests.
pub trait Source {
    fn snapshot(&self) -> impl Future<Output = Result<Registry>> + Send;
}

impl Source for RegistryReader {
    fn snapshot(&self) -> impl Future<Output = Result<Registry>> + Send {
        RegistryReader::snapshot(self)
    }
}

/// What one connection knows that the next one must learn again.
struct Live {
    /// The nick the server gave us (the welcome names it).
    self_nick: String,
    /// The nick the operator last spoke from, while MONITOR has not said it
    /// went away.
    operator_nick: Option<String>,
    /// The server advertises MONITOR.
    monitor: bool,
    /// Strangers already told they are not answered.
    refused: HashSet<String>,
}

/// The connection is over, and why. Not an error: the caller reconnects.
type Over = String;

fn send(writer: &mut LineWriter, line: &str) -> Result<(), Over> {
    writer
        .send_line(line)
        .map_err(|e: SendError| format!("could not send: {e}"))
}

enum Voice {
    /// To the operator: shows in the query buffer.
    Message,
    /// To anyone else: a NOTICE must not be auto-replied to, so a refusal
    /// cannot start a loop with somebody's bot.
    Notice,
}

fn say(writer: &mut LineWriter, voice: Voice, target: &str, body: &str) -> Result<(), Over> {
    let params = FrameParams {
        target,
        mesh_id: None,
        message_tags: false,
    };
    let framed = match voice {
        Voice::Message => frame_privmsg(&params, body),
        Voice::Notice => frame_notice(&params, body),
    };
    match framed {
        Ok(lines) => {
            for line in lines {
                send(writer, line.trim_end_matches(['\r', '\n']))?;
            }
        }
        // A target or body the framing rules refuse. The body is not logged.
        Err(e) => warn!("a line to {target} could not be framed: {e}"),
    }
    Ok(())
}

/// One connection, from registration until it ends.
///
/// `Ok(why)` is a connection that ended and can be replaced. `Err` is a fault
/// no reconnect fixes: settings the server cannot be registered with, or the
/// registry watch ending.
pub async fn serve_connection<S, C>(
    conn: Connection,
    settings: &Settings,
    source: &S,
    changes: &mut C,
    tracker: &mut Tracker,
    now_ms: &(dyn Fn() -> u64 + Sync),
) -> Result<Over>
where
    S: Source,
    C: Stream<Item = Result<SessionChange>> + Unpin,
{
    let Connection {
        mut writer,
        mut inbound,
        guard: _guard,
    } = conn;
    let (mut reg, first) = Registration::start(settings, SystemClock)
        .map_err(|e| anyhow!("[irc] settings cannot be registered with: {e}"))?;
    let mut live = Live {
        self_nick: settings.nick.clone(),
        operator_nick: None,
        monitor: false,
        refused: HashSet::new(),
    };
    for line in &first {
        if let Err(why) = send(&mut writer, line) {
            return Ok(why);
        }
    }
    loop {
        tokio::select! {
            from = inbound.recv() => {
                let line = match from {
                    Some(FromServer::Line(line)) => line,
                    Some(FromServer::Closed(why)) => return Ok(why),
                    None => return Ok("the reader ended".to_string()),
                };
                let msg = IrcMessage::parse(&line);
                let handled = on_message(
                    &msg, &mut reg, &mut live, &mut writer, settings, source, now_ms,
                )
                .await;
                if let Err(why) = handled {
                    return Ok(why);
                }
            }
            change = changes.next() => {
                let change = change.ok_or_else(|| anyhow!("the registry watch ended"))??;
                let Some(text) = tracker.on_change(&change, now_ms()) else {
                    continue;
                };
                if !reg.is_ready() || !live.monitor {
                    continue;
                }
                if let Some(nick) = live.operator_nick.clone() {
                    if let Err(why) = say(&mut writer, Voice::Message, &nick, &text) {
                        return Ok(why);
                    }
                }
            }
        }
    }
}

async fn on_message<S: Source>(
    msg: &IrcMessage,
    reg: &mut Registration<SystemClock>,
    live: &mut Live,
    writer: &mut LineWriter,
    settings: &Settings,
    source: &S,
    now_ms: &(dyn Fn() -> u64 + Sync),
) -> Result<(), Over> {
    // A server may PING mid-handshake; one that gets no PONG closes.
    if msg.command == "PING" {
        send(
            writer,
            &format!(
                "PONG :{}",
                msg.params.last().map(String::as_str).unwrap_or("")
            ),
        )?;
        return Ok(());
    }
    if msg.command == "001" {
        if let Some(given) = msg.params.first() {
            live.self_nick.clone_from(given);
        }
    }
    if msg.command == "005" && msg.params.iter().any(|t| token_is(t, "MONITOR")) {
        live.monitor = true;
    }
    let was_ready = reg.is_ready();
    match reg.on_message(msg) {
        Ok(step) => {
            for line in &step.out {
                send(writer, line)?;
            }
            if let Some(diagnostic) = step.diagnostic {
                info!("{diagnostic}");
            }
            if step.became_ready && !reg.negotiated().account_tag {
                error!(
                    "the IRC server {} did not grant account-tag, so nobody can be identified \
                     and nobody will be answered",
                    settings.server
                );
            }
        }
        // The server ended this attempt (a refused nick, rejected SASL). The
        // next connection tries again; the log says why each time.
        Err(e) if !was_ready => return Err(format!("registration failed: {e}")),
        Err(e) => warn!("the adapter reported a fault on a live connection: {e}"),
    }
    if !reg.is_ready() {
        return Ok(());
    }
    match msg.command.as_str() {
        "PRIVMSG" => on_query(msg, reg, live, writer, settings, source, now_ms).await,
        // RPL_MONOFFLINE: a monitored nick is no longer in use.
        "731" => {
            let cm = reg.isupport().casemapping;
            let gone = |nick: &str| {
                msg.params.last().is_some_and(|targets| {
                    targets.split(',').any(|t| {
                        fold_nick(t.split('!').next().unwrap_or(t), cm) == fold_nick(nick, cm)
                    })
                })
            };
            if live.operator_nick.as_deref().is_some_and(gone) {
                info!("the operator's nick went offline; unprompted updates stop until they speak");
                live.operator_nick = None;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Whether an ISUPPORT parameter is `name` or `name=value`.
fn token_is(token: &str, name: &str) -> bool {
    token.split('=').next() == Some(name)
}

async fn on_query<S: Source>(
    msg: &IrcMessage,
    reg: &Registration<SystemClock>,
    live: &mut Live,
    writer: &mut LineWriter,
    settings: &Settings,
    source: &S,
    now_ms: &(dyn Fn() -> u64 + Sync),
) -> Result<(), Over> {
    let cm = reg.isupport().casemapping;
    let (Some(target), Some(body)) = (msg.params.first(), msg.params.get(1)) else {
        return Ok(());
    };
    // Only a query to us. This client joins no channel, and would not answer
    // in one: session lines are the operator's only.
    if fold_nick(target, cm) != fold_nick(&live.self_nick, cm) {
        return Ok(());
    }
    let Some(sender) = msg
        .prefix
        .as_deref()
        .map(|p| p.split('!').next().unwrap_or(p))
        .filter(|n| !n.is_empty())
    else {
        return Ok(());
    };
    // CTCP (VERSION, ACTION, ...): not a command, and not worth a refusal.
    if body.starts_with('\u{1}') {
        return Ok(());
    }

    let account = reg.message_account(msg);
    let is_operator =
        account.is_some_and(|a| fold_nick(a, cm) == fold_nick(&settings.operator, cm));
    if !is_operator {
        let key = fold_nick(sender, cm);
        if live.refused.len() < MAX_REFUSALS && live.refused.insert(key) {
            warn!(
                sender,
                account = account.unwrap_or("(none)"),
                "a query from someone who is not the operator was refused"
            );
            let why = if reg.negotiated().account_tag {
                "I answer only my operator, by account."
            } else {
                "I cannot tell who anyone is: this server did not grant account-tag, so I \
                 answer nobody."
            };
            say(writer, Voice::Notice, sender, why)?;
        }
        return Ok(());
    }

    let same_nick = live
        .operator_nick
        .as_deref()
        .is_some_and(|n| fold_nick(n, cm) == fold_nick(sender, cm));
    if !same_nick {
        live.operator_nick = Some(sender.to_string());
        if live.monitor {
            send(writer, &format!("MONITOR + {sender}"))?;
        }
    }

    let lowered = body.to_lowercase();
    let words: Vec<&str> = lowered.split_whitespace().collect();
    let lines: Vec<String> = match words.as_slice() {
        ["list" | "ls"] => listing(source, false, now_ms()).await,
        ["list" | "ls", "all"] => listing(source, true, now_ms()).await,
        ["help"] => vec![
            "list: live sessions, the ones waiting on you first. list all: workers and \
             one-shot sessions too."
                .to_string(),
            if live.monitor {
                "I also tell you here when a session starts, waits on you, fails or ends."
                    .to_string()
            } else {
                "This server has no MONITOR, so I cannot tell whether your nick is still \
                 yours, and I send nothing unprompted."
                    .to_string()
            },
        ],
        _ => vec!["I know `list`, `list all` and `help`.".to_string()],
    };
    for line in &lines {
        say(writer, Voice::Message, sender, line)?;
    }
    Ok(())
}

async fn listing<S: Source>(source: &S, all: bool, now_ms: u64) -> Vec<String> {
    let mut lines = match source.snapshot().await {
        Ok(reg) => list_lines(&reg, all, now_ms),
        Err(e) => {
            error!("the registry could not be read for `list`: {e}");
            return vec![format!("I could not read the registry: {e}")
                .chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect()];
        }
    };
    if lines.len() > MAX_LIST_LINES {
        let more = lines.len() - MAX_LIST_LINES;
        lines.truncate(MAX_LIST_LINES);
        lines.push(format!("({more} more lines not shown)"));
    }
    lines
}

fn wall_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Keep one connection up until a fault no reconnect fixes.
///
/// A lost connection, or a server that cannot be reached, is logged and
/// retried after `[irc] reconnect_secs`. The registry is followed the whole
/// time, connected or not, so what counts as news is right when a connection
/// comes back; changes that happen while there is none are not replayed.
pub async fn run<S, C>(settings: &Settings, source: &S, changes: &mut C) -> Result<()>
where
    S: Source,
    C: Stream<Item = Result<SessionChange>> + Unpin,
{
    let mut tracker = Tracker::seeded(&source.snapshot().await?);
    let pause = settings.reconnect.as_secs();
    loop {
        match transport::connect_with_trust(
            &settings.server,
            settings.tls,
            &settings.trust,
            settings.connect_timeout,
        )
        .await
        {
            Ok(conn) => {
                info!("connected to IRC server {}", settings.server);
                let why = serve_connection(conn, settings, source, changes, &mut tracker, &wall_ms)
                    .await?;
                warn!(
                    "the IRC connection to {} ended ({why}); reconnecting in {pause}s",
                    settings.server
                );
            }
            Err(e) => error!(
                "cannot connect to IRC server {}: {e}; retrying in {pause}s",
                settings.server
            ),
        }
        let wait = tokio::time::sleep(settings.reconnect);
        tokio::pin!(wait);
        loop {
            tokio::select! {
                () = &mut wait => break,
                change = changes.next() => {
                    let change = change.ok_or_else(|| anyhow!("the registry watch ended"))??;
                    let _ = tracker.on_change(&change, wall_ms());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::Duration;

    use futures::channel::mpsc::{unbounded, UnboundedReceiver, UnboundedSender};
    use mu_coding::serve::registry::{entry_key, SessionEntry};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines};
    use tokio::io::{ReadHalf, WriteHalf};

    /// The server end of an in-memory connection, driven line by line.
    struct Server {
        r: Lines<BufReader<ReadHalf<DuplexStream>>>,
        w: WriteHalf<DuplexStream>,
    }

    impl Server {
        async fn send(&mut self, line: &str) {
            self.w
                .write_all(format!("{line}\r\n").as_bytes())
                .await
                .unwrap();
        }

        /// The next line the client sent.
        async fn next(&mut self) -> String {
            tokio::time::timeout(Duration::from_secs(5), self.r.next_line())
                .await
                .expect("the client sent nothing within 5s")
                .unwrap()
                .expect("the client closed")
        }

        /// Prove the client has sent nothing more: its next line is the
        /// answer to a PING sent now.
        async fn quiet(&mut self, token: &str) {
            self.send(&format!("PING :{token}")).await;
            assert_eq!(self.next().await, format!("PONG :{token}"));
        }

        /// Walk the client through registration, granting `caps` of what it
        /// asks for and advertising `isupport`.
        async fn register(&mut self, caps: &str, isupport: &str) {
            assert!(self.next().await.starts_with("CAP LS"));
            assert_eq!(self.next().await, "NICK mu");
            assert!(self.next().await.starts_with("USER "));
            self.send(&format!(":srv CAP * LS :{caps}")).await;
            if !caps.is_empty() {
                let req = self.next().await;
                let asked = req.strip_prefix("CAP REQ :").expect("a CAP REQ");
                self.send(&format!(":srv CAP * ACK :{asked}")).await;
            }
            assert_eq!(self.next().await, "CAP END");
            self.send(":srv 001 mu :welcome").await;
            self.send(&format!(":srv 005 mu {isupport} :are supported"))
                .await;
            self.quiet("registered").await;
        }
    }

    fn connection() -> (Connection, Server) {
        let (client, server) = tokio::io::duplex(1 << 16);
        let (r, w) = tokio::io::split(server);
        (
            transport::spawn_connection(Box::new(client)),
            Server {
                r: BufReader::new(r).lines(),
                w,
            },
        )
    }

    fn settings() -> Settings {
        let v: toml::Value =
            "server = \"irc.test:6667\"\ntls = false\nnick = \"mu\"\noperator = \"tc\"\n"
                .parse()
                .unwrap();
        Settings::from_section(Some(&v)).unwrap()
    }

    fn entry(session: &str, status: &str) -> SessionEntry {
        serde_json::from_value(serde_json::json!({
            "session_id": session, "daemon_id": "d1", "is_remote": false,
            "provider_kind": "p", "model": "m", "status": status,
            "started_at_unix_ms": 0, "last_activity_unix_ms": 0,
            "ask_count": 0, "tool_call_count": 0, "cwd": "/w/repo",
            "first_prompt": "secret plan",
        }))
        .unwrap()
    }

    /// A registry that answers every read with the same thing.
    struct Fixed(Mutex<std::result::Result<Registry, String>>);

    impl Fixed {
        fn of(sessions: Vec<SessionEntry>) -> Self {
            Self(Mutex::new(Ok(Registry {
                sessions,
                ..Registry::default()
            })))
        }
    }

    impl Source for Fixed {
        fn snapshot(&self) -> impl Future<Output = Result<Registry>> + Send {
            let r = self.0.lock().unwrap().clone().map_err(|e| anyhow!(e));
            async move { r }
        }
    }

    type Changes = (
        UnboundedSender<Result<SessionChange>>,
        UnboundedReceiver<Result<SessionChange>>,
    );

    const CAPS: &str = "account-tag message-tags";
    const ISUPPORT: &str = "MONITOR=100 CASEMAPPING=ascii";
    const FROM_TC: &str = "@account=tc :tc!u@h PRIVMSG mu";

    /// Run `script` against a client serving one connection; the client must
    /// still be serving when the script finishes.
    async fn with_client<F>(source: &Fixed, changes: &mut Changes, script: F)
    where
        F: AsyncFnOnce(&mut Server, &UnboundedSender<Result<SessionChange>>),
    {
        let (conn, mut server) = connection();
        let settings = settings();
        let mut tracker = Tracker::default();
        let (tx, rx) = (&changes.0, &mut changes.1);
        let client = serve_connection(conn, &settings, source, rx, &mut tracker, &|| 60_000);
        tokio::select! {
            ended = client => panic!("the client stopped serving: {ended:?}"),
            () = script(&mut server, tx) => {}
        }
    }

    #[tokio::test]
    async fn the_operator_gets_the_list_in_their_query() {
        let source = Fixed::of(vec![
            entry("a", "idle"),
            entry("b", "awaiting_input_required"),
        ]);
        with_client(&source, &mut unbounded(), async |s, _| {
            s.register(CAPS, ISUPPORT).await;
            s.send(&format!("{FROM_TC} :list")).await;
            // First contact: the nick is watched, then the answer.
            assert_eq!(s.next().await, "MONITOR + tc");
            let first = s.next().await;
            assert!(
                first.starts_with("PRIVMSG tc :WAITING repo: secret plan"),
                "{first}"
            );
            assert!(first.ends_with("d1.b"), "{first}");
            let second = s.next().await;
            assert!(second.starts_with("PRIVMSG tc :idle ") && second.ends_with("d1.a"));
            s.quiet("after-list").await;

            // A phone capitalises; the nick is already watched.
            s.send(&format!("{FROM_TC} :List All")).await;
            assert!(s.next().await.starts_with("PRIVMSG tc :WAITING "));
            assert!(s.next().await.starts_with("PRIVMSG tc :idle "));
            s.send(&format!("{FROM_TC} :what")).await;
            assert_eq!(
                s.next().await,
                "PRIVMSG tc :I know `list`, `list all` and `help`."
            );
            s.send(&format!("{FROM_TC} :help")).await;
            assert!(s
                .next()
                .await
                .starts_with("PRIVMSG tc :list: live sessions"));
            assert!(s.next().await.contains("I also tell you here"));
        })
        .await;
    }

    #[tokio::test]
    async fn nobody_but_the_operator_account_is_answered() {
        let source = Fixed::of(vec![entry("a", "idle")]);
        with_client(&source, &mut unbounded(), async |s, _| {
            s.register(CAPS, ISUPPORT).await;
            // The operator's NICK on another account, and on no account.
            s.send("@account=mallory :tc!u@h PRIVMSG mu :list").await;
            assert_eq!(
                s.next().await,
                "NOTICE tc :I answer only my operator, by account."
            );
            s.send(":tc!u@h PRIVMSG mu :list").await;
            s.send("@account=mallory :tc!u@h PRIVMSG mu :help").await;
            // Refused once; after that, nothing.
            s.quiet("refused-once").await;
            s.send(":eve!u@h PRIVMSG mu :list").await;
            assert!(s.next().await.starts_with("NOTICE eve :I answer only"));
            // A channel line, and a CTCP from the operator, are not commands.
            s.send("@account=tc :tc!u@h PRIVMSG #chan :list").await;
            s.send("@account=tc :tc!u@h PRIVMSG mu :\u{1}VERSION\u{1}")
                .await;
            s.quiet("ignored").await;
        })
        .await;
    }

    #[tokio::test]
    async fn without_account_tag_nobody_is_answered() {
        let source = Fixed::of(vec![entry("a", "idle")]);
        with_client(&source, &mut unbounded(), async |s, _| {
            s.register("", ISUPPORT).await;
            // The tag is there, but the server never agreed to vouch for it.
            s.send(&format!("{FROM_TC} :list")).await;
            let refusal = s.next().await;
            assert!(
                refusal.starts_with("NOTICE tc :I cannot tell who anyone is"),
                "{refusal}"
            );
            s.quiet("nobody").await;
        })
        .await;
    }

    fn put(e: SessionEntry) -> Result<SessionChange> {
        Ok(SessionChange::Put(entry_key(&e), Box::new(e)))
    }

    #[tokio::test]
    async fn changes_reach_the_operator_only_while_their_nick_is_known_to_be_theirs() {
        let source = Fixed::of(vec![]);
        with_client(&source, &mut unbounded(), async |s, changes| {
            s.register(CAPS, ISUPPORT).await;
            // Nobody has spoken: news has nowhere safe to go.
            changes.unbounded_send(put(entry("early", "idle"))).unwrap();
            s.quiet("no-operator-yet").await;

            s.send(&format!("{FROM_TC} :help")).await;
            assert_eq!(s.next().await, "MONITOR + tc");
            s.next().await;
            s.next().await;
            changes.unbounded_send(put(entry("n", "asking"))).unwrap();
            let line = s.next().await;
            assert!(
                line.starts_with("PRIVMSG tc :new: working repo: secret plan"),
                "{line}"
            );
            changes
                .unbounded_send(put(entry("n", "awaiting_input_required")))
                .unwrap();
            assert!(s.next().await.starts_with("PRIVMSG tc :WAITING "));

            // Another nick going offline changes nothing; the operator's does.
            s.send(":srv 731 mu :other").await;
            changes
                .unbounded_send(Ok(SessionChange::Gone("d1.early".into())))
                .unwrap();
            assert!(s.next().await.starts_with("PRIVMSG tc :ended: "));
            s.send(":srv 731 mu :TC!u@h").await;
            s.quiet("offline-seen").await;
            changes
                .unbounded_send(Ok(SessionChange::Gone("d1.n".into())))
                .unwrap();
            s.quiet("nothing-to-a-nick-that-left").await;

            // Speaking again, from a new nick, re-arms it there.
            s.send("@account=tc :tc2!u@h PRIVMSG mu :what").await;
            assert_eq!(s.next().await, "MONITOR + tc2");
            s.next().await;
            changes.unbounded_send(put(entry("z", "idle"))).unwrap();
            assert!(s.next().await.starts_with("PRIVMSG tc2 :new: idle "));
        })
        .await;
    }

    #[tokio::test]
    async fn a_server_without_monitor_gets_answers_but_no_unprompted_lines() {
        let source = Fixed::of(vec![]);
        with_client(&source, &mut unbounded(), async |s, changes| {
            s.register(CAPS, "CASEMAPPING=ascii").await;
            s.send(&format!("{FROM_TC} :help")).await;
            assert!(s.next().await.starts_with("PRIVMSG tc :list: "));
            assert!(s.next().await.contains("This server has no MONITOR"));
            changes.unbounded_send(put(entry("n", "asking"))).unwrap();
            s.quiet("no-monitor").await;
            s.send(&format!("{FROM_TC} :list")).await;
            assert_eq!(s.next().await, "PRIVMSG tc :no live sessions");
        })
        .await;
    }

    #[tokio::test]
    async fn a_registry_that_cannot_be_read_is_said_and_a_long_list_is_cut() {
        let failing = Fixed(Mutex::new(Err("nats\r\nis down".to_string())));
        with_client(&failing, &mut unbounded(), async |s, _| {
            s.register(CAPS, ISUPPORT).await;
            s.send(&format!("{FROM_TC} :list")).await;
            s.next().await;
            assert_eq!(
                s.next().await,
                "PRIVMSG tc :I could not read the registry: nats  is down"
            );
        })
        .await;

        let many: Vec<SessionEntry> = (0..MAX_LIST_LINES + 3)
            .map(|i| entry(&format!("s{i}"), "idle"))
            .collect();
        with_client(&Fixed::of(many), &mut unbounded(), async |s, _| {
            s.register(CAPS, ISUPPORT).await;
            s.send(&format!("{FROM_TC} :list")).await;
            s.next().await;
            for _ in 0..MAX_LIST_LINES {
                assert!(s.next().await.starts_with("PRIVMSG tc :idle "));
            }
            assert_eq!(s.next().await, "PRIVMSG tc :(3 more lines not shown)");
            s.quiet("cut").await;
        })
        .await;
    }

    #[tokio::test]
    async fn a_ping_during_registration_is_answered() {
        let source = Fixed::of(vec![]);
        with_client(&source, &mut unbounded(), async |s, _| {
            assert!(s.next().await.starts_with("CAP LS"));
            s.next().await;
            s.next().await;
            s.quiet("mid-handshake").await;
        })
        .await;
    }

    #[tokio::test]
    async fn a_closed_connection_can_be_replaced_and_a_dead_watch_cannot() {
        let source = Fixed::of(vec![]);
        let settings = settings();

        // The server goes away: `Ok`, with a reason.
        let (conn, mut server) = connection();
        let mut changes = unbounded();
        let mut tracker = Tracker::default();
        let client = serve_connection(
            conn,
            &settings,
            &source,
            &mut changes.1,
            &mut tracker,
            &|| 0,
        );
        let (ended, ()) = tokio::join!(client, async {
            server.register(CAPS, ISUPPORT).await;
            drop(server);
        });
        assert!(ended.is_ok(), "{ended:?}");

        // A refused nick ends the attempt, not the program.
        let (conn, mut server) = connection();
        let client = serve_connection(
            conn,
            &settings,
            &source,
            &mut changes.1,
            &mut tracker,
            &|| 0,
        );
        let (ended, ()) = tokio::join!(client, async {
            server.next().await;
            server
                .send(":srv 433 * mu :Nickname is already in use")
                .await;
        });
        let why = ended.expect("a failed registration is retried");
        assert!(why.starts_with("registration failed"), "{why}");

        // The registry watch ending is not something a reconnect fixes.
        let (conn, _server) = connection();
        let (tx, mut rx) = unbounded::<Result<SessionChange>>();
        drop(tx);
        let ended = serve_connection(conn, &settings, &source, &mut rx, &mut tracker, &|| 0).await;
        assert!(ended.unwrap_err().to_string().contains("watch ended"));
    }
}
