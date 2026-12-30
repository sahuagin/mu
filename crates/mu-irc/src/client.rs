//! The connection: register, answer the operator, tell them what changed.
//!
//! [`serve_connection`] is one connection's life and takes the connection as a
//! value, so tests drive it over an in-memory stream with a scripted server.
//! [`run`] keeps one up: connect, serve, wait, again.
//!
//! **Who is answered.** A query is answered only when the server's
//! `account-tag` on it names `[irc] operator`. A nick proves nothing; anyone
//! else is told so once and logged. A server that does not grant
//! `account-tag` leaves nobody answerable, so the client refuses to run on
//! one ([`Unusable::NoAccountTag`]) instead of staying connected for nobody.
//!
//! **Who is told unprompted.** Changes go to the nick the operator last spoke
//! from on this connection, and only while the server is watching that nick
//! for us and has said its holder is the operator. A nick in use proves
//! nothing about who uses it, so once the server confirms the `MONITOR` entry
//! (730) the client asks `WHOIS`, and delivery starts only if that names the
//! operator's account (330). The entry was in place before the WHOIS was
//! asked, so a change of holder after it is reported (731), and that stops
//! delivery until the operator speaks again. Only that one nick is ever on
//! the monitor list; an entry the server refuses (734) is logged and nothing
//! is sent unprompted. A server without `MONITOR` gets no unprompted lines at
//! all, and `help` says so. Not covered: the holder logging out of the
//! account while keeping the nick.
//!
//! **A server that goes quiet during registration** is given
//! `[irc] connect_timeout_secs` to finish it; then the attempt ends and the
//! next one starts.

use std::collections::HashSet;
use std::future::Future;

use anyhow::{anyhow, Result};
use futures::{Stream, StreamExt};
use mu_coding::serve::registry::{Registry, RegistryReader, SessionChange};
use mu_irc_core::adapter::{AdapterError, IrcMessage, Registration, SystemClock, Transport};
use mu_irc_core::casemap::fold_nick;
use mu_irc_core::framing::{frame_notice, frame_privmsg, FrameParams};
use mu_irc_core::transport::{self, ConnectError, Connection, FromServer, LineWriter, SendError};
use tracing::{error, info, warn};

use crate::config::Settings;
use crate::view::{list_parts, Tracker};

/// The most lines one `list` sends. The rest are counted on a last line: a
/// phone cannot use more, and a server throttles a client that floods.
const MAX_LIST_LINES: usize = 40;
/// How many distinct strangers are told they are not answered, per
/// connection. Past it they are ignored, so a crowd cannot make this client
/// flood itself off the server.
const MAX_REFUSALS: usize = 64;

/// Why this client cannot do its job on this server at all. Reconnecting
/// changes nothing, so [`serve_connection`] and [`run`] end with it.
#[derive(Debug, thiserror::Error)]
pub enum Unusable {
    #[error(
        "the IRC server {server} does not provide the account-tag capability, so no sender can be \
         identified and nobody would be answered; enable account-tag on the server (it is part \
         of IRCv3 and on by default in Ergo) or point [irc] server at one that has it"
    )]
    NoAccountTag { server: String },
    /// The server will not take the login this client was configured with.
    /// The next attempt would present the same one.
    #[error(
        "the IRC server {server} did not accept this client's login: {fault}; check [irc] \
         sasl_user and sasl_password_file against the account on the server, or remove them to \
         connect without an account"
    )]
    Login { server: String, fault: String },
    /// `[irc]` names a server that cannot be connected to as written.
    #[error("[irc] cannot be connected with as configured: {fault}; correct [irc] server or its TLS settings")]
    Address { fault: String },
}

/// A connect failure that is the configuration's, not the network's.
fn permanent(e: &ConnectError) -> bool {
    matches!(
        e,
        ConnectError::BadServer(_)
            | ConnectError::BadServerName(_)
            | ConnectError::NoTrustAnchors(_)
            | ConnectError::TlsConfig(_)
    )
}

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
    /// The nick unprompted lines go to: the one the operator last spoke
    /// from, once the server confirmed it is watching it and until it says
    /// the nick went away.
    operator_nick: Option<String>,
    /// The nick the operator last spoke from, while the server has not yet
    /// said both that it watches it and that its holder is the operator.
    /// Nothing is sent to it unprompted.
    pending_nick: Option<String>,
    /// The server confirmed the watch on `pending_nick` and was asked who
    /// holds it.
    pending_whois: bool,
    /// The server advertises MONITOR.
    monitor: bool,
    /// Strangers already told they are not answered.
    refused: HashSet<String>,
    /// Why the connection ended, when no other connection would do better.
    unusable: Option<Unusable>,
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
/// no reconnect fixes: settings the server cannot be registered with, a
/// server this client cannot work on ([`Unusable`]), or the registry watch
/// ending.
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
        pending_nick: None,
        pending_whois: false,
        monitor: false,
        refused: HashSet::new(),
        unusable: None,
    };
    for line in &first {
        if let Err(why) = send(&mut writer, line) {
            return Ok(why);
        }
    }
    let deadline = tokio::time::sleep(settings.connect_timeout);
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            // A server that accepted the connection and then never finished
            // registration would otherwise hold this client forever.
            () = &mut deadline, if !reg.is_ready() => {
                return Ok(format!(
                    "registration did not complete within {}s ([irc] connect_timeout_secs)",
                    settings.connect_timeout.as_secs()
                ));
            }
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
                    return match live.unusable.take() {
                        Some(unusable) => Err(unusable.into()),
                        None => Ok(why),
                    };
                }
                // Without account-tag nobody can be answered, whether the
                // server never granted it or withdrew it (CAP DEL) later.
                if reg.is_ready() && !reg.negotiated().account_tag {
                    return Err(Unusable::NoAccountTag {
                        server: settings.server.clone(),
                    }
                    .into());
                }
            }
            change = changes.next() => {
                let change = change.ok_or_else(|| anyhow!("the registry watch ended"))??;
                let lines = tracker.on_change(&change, now_ms());
                if !reg.is_ready() || !live.monitor {
                    continue;
                }
                let Some(nick) = live.operator_nick.clone() else {
                    continue;
                };
                for text in &lines {
                    if let Err(why) = say(&mut writer, Voice::Message, &nick, text) {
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
    if msg.command == "005" && !live.monitor && msg.params.iter().any(|t| token_is(t, "MONITOR")) {
        live.monitor = true;
        // The list must hold only the operator's current nick. A server that
        // keeps a client's state across connections may hand back an old
        // list, so start from an empty one.
        send(writer, "MONITOR C")?;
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
        }
        // The server would not take the login. The next attempt would send
        // the same credentials, so this is not retried.
        Err(
            e @ (AdapterError::SaslUnsupported
            | AdapterError::SaslRejected
            | AdapterError::SaslFailed),
        ) if !was_ready => {
            live.unusable = Some(Unusable::Login {
                server: settings.server.clone(),
                fault: e.to_string(),
            });
            return Err(format!("registration failed: {e}"));
        }
        // The server ended this attempt (a nick in use, say). The next
        // connection tries again; the log says why each time.
        Err(e) if !was_ready => return Err(format!("registration failed: {e}")),
        Err(e) => warn!("the adapter reported a fault on a live connection: {e}"),
    }
    if !reg.is_ready() {
        return Ok(());
    }
    match msg.command.as_str() {
        "PRIVMSG" => on_query(msg, reg, live, writer, settings, source, now_ms).await,
        // The server renamed someone. When it is us, queries now come to
        // the new nick.
        "NICK" => {
            let cm = reg.isupport().casemapping;
            let who = msg
                .prefix
                .as_deref()
                .map(|p| p.split('!').next().unwrap_or(p));
            if let (Some(who), Some(new)) = (who, msg.params.first()) {
                if fold_nick(who, cm) == fold_nick(&live.self_nick, cm) {
                    warn!("the server changed this client's nick from {who} to {new}");
                    live.self_nick.clone_from(new);
                }
            }
            Ok(())
        }
        // RPL_MONONLINE: the server is watching these nicks and they are in
        // use. Only now is the nick the operator spoke from sent anything
        // unprompted.
        "730" => {
            if let Some(nick) = live.pending_nick.as_deref() {
                if !live.pending_whois && names(msg, nick, 1, reg) {
                    send(writer, &format!("WHOIS {nick}"))?;
                    live.pending_whois = true;
                }
            }
            Ok(())
        }
        // RPL_WHOISACCOUNT: who holds the watched nick. The watch was in
        // place before this was asked, so a later change of holder is a 731.
        "330" => {
            let cm = reg.isupport().casemapping;
            let ours = live.pending_whois
                && live
                    .pending_nick
                    .as_deref()
                    .is_some_and(|n| names(msg, n, 1, reg));
            let operator = msg
                .params
                .get(2)
                .is_some_and(|a| fold_nick(a, cm) == fold_nick(&settings.operator, cm));
            if ours && operator {
                live.operator_nick = live.pending_nick.take();
                live.pending_whois = false;
            }
            Ok(())
        }
        // RPL_ENDOFWHOIS with the nick still pending: its holder is on
        // another account or none, so it is not the operator any more.
        "318" => {
            if live.pending_whois {
                if let Some(nick) = live.pending_nick.take_if(|n| names(msg, n, 1, reg)) {
                    live.pending_whois = false;
                    warn!(
                        "the nick {nick} the operator spoke from is now held by someone not on \
                         the operator's account; nothing is sent to it unprompted"
                    );
                    send(writer, &format!("MONITOR - {nick}"))?;
                }
            }
            Ok(())
        }
        // RPL_MONOFFLINE: a monitored nick is no longer in use. Whoever uses
        // it next is not known to be the operator, so it is taken off the
        // list too: a later 730 for it must not start delivery again.
        "731" => {
            let mut gone = Vec::new();
            for slot in [&mut live.operator_nick, &mut live.pending_nick] {
                if slot.as_deref().is_some_and(|n| names(msg, n, 1, reg)) {
                    gone.extend(slot.take());
                }
            }
            if live.pending_nick.is_none() {
                live.pending_whois = false;
            }
            for nick in gone {
                info!(
                    "the operator's nick {nick} went offline; unprompted updates stop until \
                     they speak"
                );
                send(writer, &format!("MONITOR - {nick}"))?;
            }
            Ok(())
        }
        // ERR_MONLISTFULL: the server refused the entry, so it is not
        // watching the nick and nothing may be sent to it unprompted.
        "734" => {
            if live
                .pending_nick
                .as_deref()
                .is_some_and(|n| names(msg, n, 2, reg))
            {
                error!(
                    "the IRC server {} refused to MONITOR the operator's nick (its monitor list \
                     is full: {}); queries are still answered, but nothing is sent unprompted \
                     until the operator speaks again",
                    settings.server,
                    msg.params
                        .get(1)
                        .map(String::as_str)
                        .unwrap_or("no limit given")
                );
                live.pending_nick = None;
                live.pending_whois = false;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Whether parameter `at` of a MONITOR numeric, a comma-separated list of
/// nicks or `nick!user@host` masks, names `nick`.
fn names(msg: &IrcMessage, nick: &str, at: usize, reg: &Registration<SystemClock>) -> bool {
    let cm = reg.isupport().casemapping;
    msg.params.get(at).is_some_and(|targets| {
        targets
            .split(',')
            .any(|t| fold_nick(t.split('!').next().unwrap_or(t), cm) == fold_nick(nick, cm))
    })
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
            say(
                writer,
                Voice::Notice,
                sender,
                "I answer only my operator, by account.",
            )?;
        }
        return Ok(());
    }

    // The operator spoke from a nick the server is not yet watching for us:
    // watch it, and only it. Delivery there starts when the server confirms.
    let watched = [&live.operator_nick, &live.pending_nick]
        .into_iter()
        .flatten()
        .any(|n| fold_nick(n, cm) == fold_nick(sender, cm));
    if live.monitor && !watched {
        let old = [live.operator_nick.take(), live.pending_nick.take()];
        for nick in old.into_iter().flatten() {
            send(writer, &format!("MONITOR - {nick}"))?;
        }
        live.pending_nick = Some(sender.to_string());
        live.pending_whois = false;
        send(writer, &format!("MONITOR + {sender}"))?;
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
    let (mut lines, notes) = match source.snapshot().await {
        Ok(reg) => list_parts(&reg, all, now_ms),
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
        lines.push(format!("({more} more sessions not shown)"));
    }
    // What the list leaves out is said whatever its length.
    lines.extend(notes);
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
            Err(e) if permanent(&e) => {
                return Err(Unusable::Address {
                    fault: e.to_string(),
                }
                .into())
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
                    tracker.on_change(&change, wall_ms());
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
            if isupport.contains("MONITOR") {
                assert_eq!(self.next().await, "MONITOR C");
            }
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
    async fn a_server_without_account_tag_is_refused_not_served() {
        let source = Fixed::of(vec![entry("a", "idle")]);
        let settings = settings();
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
            assert!(server.next().await.starts_with("CAP LS"));
            server.next().await;
            server.next().await;
            server.send(":srv CAP * LS :message-tags").await;
            let req = server.next().await;
            let asked = req.strip_prefix("CAP REQ :").expect("a CAP REQ");
            server.send(&format!(":srv CAP * ACK :{asked}")).await;
            assert_eq!(server.next().await, "CAP END");
            server.send(":srv 001 mu :welcome").await;
        });
        let e = ended.expect_err("not a connection to retry");
        assert!(
            matches!(
                e.downcast_ref::<Unusable>(),
                Some(Unusable::NoAccountTag { server }) if server == "irc.test:6667"
            ),
            "{e:?}"
        );
        assert!(e.to_string().contains("enable account-tag"), "{e}");
    }

    #[tokio::test]
    async fn a_query_reaches_the_client_under_the_nick_the_server_gave_it() {
        let source = Fixed::of(vec![]);
        with_client(&source, &mut unbounded(), async |s, _| {
            s.register(CAPS, "CASEMAPPING=ascii").await;
            // Somebody else's rename is not ours.
            s.send(":tc!u@h NICK tc_").await;
            s.send("@account=tc :tc!u@h PRIVMSG mu2 :list").await;
            s.quiet("not-us-yet").await;
            // Services rename us: the old nick is no longer ours.
            s.send(":MU!u@h NICK mu2").await;
            s.send("@account=tc :tc!u@h PRIVMSG mu2 :list").await;
            assert_eq!(s.next().await, "PRIVMSG tc :no live sessions");
            s.send("@account=tc :tc!u@h PRIVMSG mu :list").await;
            s.quiet("the-old-nick-is-not-us").await;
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
            // Asked for is not watched: nothing until the server confirms.
            changes
                .unbounded_send(put(entry("unconfirmed", "asking")))
                .unwrap();
            s.quiet("monitor-not-confirmed").await;
            s.send(":srv 730 mu :other!u@h,TC!u@h").await;
            // In use is not the same as the operator's: ask who holds it.
            assert_eq!(s.next().await, "WHOIS tc");
            changes
                .unbounded_send(put(entry("unverified", "asking")))
                .unwrap();
            s.quiet("holder-not-known").await;
            s.send(":srv 330 mu tc TC :is logged in as").await;
            s.send(":srv 318 mu tc :End of /WHOIS list").await;
            s.quiet("confirmed").await;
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
            // It comes off the list, so its next user is never told anything.
            assert_eq!(s.next().await, "MONITOR - tc");
            changes
                .unbounded_send(Ok(SessionChange::Gone("d1.n".into())))
                .unwrap();
            s.send(":srv 730 mu :tc!someone@else").await;
            changes.unbounded_send(put(entry("y", "idle"))).unwrap();
            s.quiet("nothing-to-a-nick-that-left").await;

            // Speaking again, from a new nick, re-arms it there.
            s.send("@account=tc :tc2!u@h PRIVMSG mu :what").await;
            assert_eq!(s.next().await, "MONITOR + tc2");
            s.next().await;
            s.send(":srv 730 mu :tc2!u@h").await;
            assert_eq!(s.next().await, "WHOIS tc2");
            s.send(":srv 330 mu tc2 tc :is logged in as").await;
            s.quiet("confirmed-again").await;
            changes.unbounded_send(put(entry("z", "idle"))).unwrap();
            assert!(s.next().await.starts_with("PRIVMSG tc2 :new: idle "));

            // A third nick: the second leaves the list, so it holds one.
            s.send("@account=tc :tc3!u@h PRIVMSG mu :what").await;
            assert_eq!(s.next().await, "MONITOR - tc2");
            assert_eq!(s.next().await, "MONITOR + tc3");
            s.next().await;
        })
        .await;
    }

    #[tokio::test]
    async fn a_nick_taken_over_before_the_watch_began_is_told_nothing() {
        let source = Fixed::of(vec![]);
        with_client(&source, &mut unbounded(), async |s, changes| {
            s.register(CAPS, ISUPPORT).await;
            s.send(&format!("{FROM_TC} :what")).await;
            assert_eq!(s.next().await, "MONITOR + tc");
            s.next().await;
            // The operator left and someone else took the nick before the
            // server processed the MONITOR: it is in use, so 730, no 731.
            s.send(":srv 730 mu :tc!eve@elsewhere").await;
            assert_eq!(s.next().await, "WHOIS tc");
            // On another account:
            s.send(":srv 330 mu tc mallory :is logged in as").await;
            s.send(":srv 318 mu tc :End of /WHOIS list").await;
            assert_eq!(s.next().await, "MONITOR - tc");
            changes.unbounded_send(put(entry("n", "asking"))).unwrap();
            s.quiet("another-account").await;

            // On no account at all: no 330, only the end.
            s.send(&format!("{FROM_TC} :what")).await;
            assert_eq!(s.next().await, "MONITOR + tc");
            s.next().await;
            s.send(":srv 730 mu :tc!eve@elsewhere").await;
            assert_eq!(s.next().await, "WHOIS tc");
            s.send(":srv 318 mu tc :End of /WHOIS list").await;
            assert_eq!(s.next().await, "MONITOR - tc");
            // A stray account line afterwards arms nothing.
            s.send(":srv 330 mu tc tc :is logged in as").await;
            changes.unbounded_send(put(entry("m", "asking"))).unwrap();
            s.quiet("no-account").await;
        })
        .await;
    }

    #[tokio::test]
    async fn a_server_that_never_finishes_registration_is_given_up_on() {
        let v: toml::Value = "server = \"irc.test:6667\"\ntls = false\nnick = \"mu\"\n\
                              operator = \"tc\"\nconnect_timeout_secs = 1\n"
            .parse()
            .unwrap();
        let settings = Settings::from_section(Some(&v)).unwrap();
        let source = Fixed::of(vec![]);
        let (conn, _server) = connection();
        let mut changes = unbounded();
        let mut tracker = Tracker::default();
        let why = serve_connection(
            conn,
            &settings,
            &source,
            &mut changes.1,
            &mut tracker,
            &|| 0,
        )
        .await
        .expect("an attempt to retry, not a fault");
        assert!(
            why.contains("registration did not complete") && why.contains("connect_timeout_secs"),
            "{why}"
        );
    }

    #[tokio::test]
    async fn a_login_the_server_will_not_take_is_not_retried() {
        let dir = std::env::temp_dir().join(format!("mu-irc-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let pass = dir.join("pass");
        std::fs::write(&pass, "not-a-real-password\n").unwrap();
        let v: toml::Value = format!(
            "server = \"irc.test:6697\"\nnick = \"mu\"\noperator = \"tc\"\n\
             sasl_user = \"mu\"\nsasl_password_file = {:?}\n",
            pass.to_str().unwrap()
        )
        .parse()
        .unwrap();
        let settings = Settings::from_section(Some(&v)).unwrap();
        let source = Fixed::of(vec![]);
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
            assert!(server.next().await.starts_with("CAP LS"));
            // SASL is configured and this server has none.
            server.send(":srv CAP * LS :account-tag message-tags").await;
        });
        std::fs::remove_dir_all(&dir).unwrap();
        let e = ended.expect_err("the same login would be refused again");
        assert!(
            matches!(e.downcast_ref::<Unusable>(), Some(Unusable::Login { .. })),
            "{e:?}"
        );
        assert!(e.to_string().contains("sasl_password_file"), "{e}");
    }

    #[tokio::test]
    async fn a_server_address_that_cannot_be_used_ends_the_client() {
        let mut settings = settings();
        settings.server = "irc.test:notaport".to_string();
        let source = Fixed::of(vec![]);
        let mut changes = unbounded::<Result<SessionChange>>();
        let e = tokio::time::timeout(
            Duration::from_secs(5),
            run(&settings, &source, &mut changes.1),
        )
        .await
        .expect("no retry loop")
        .expect_err("not a connection to wait for");
        assert!(
            matches!(e.downcast_ref::<Unusable>(), Some(Unusable::Address { .. })),
            "{e:?}"
        );
        // A refused or timed-out connection is the network's, and is retried.
        assert!(!permanent(&ConnectError::Timeout(
            "h:1".into(),
            Duration::from_secs(1)
        )));
    }

    #[tokio::test]
    async fn a_refused_monitor_entry_sends_nothing_unprompted() {
        let source = Fixed::of(vec![]);
        with_client(&source, &mut unbounded(), async |s, changes| {
            s.register(CAPS, ISUPPORT).await;
            s.send(&format!("{FROM_TC} :what")).await;
            assert_eq!(s.next().await, "MONITOR + tc");
            s.next().await;
            s.send(":srv 734 mu 100 tc :Monitor list is full").await;
            changes.unbounded_send(put(entry("n", "asking"))).unwrap();
            // A late "online" for a nick we are not waiting on arms nothing.
            s.send(":srv 730 mu :tc!u@h").await;
            changes.unbounded_send(put(entry("m", "asking"))).unwrap();
            s.quiet("refused-entry").await;
            // Queries are still answered, and speaking tries again.
            s.send(&format!("{FROM_TC} :list")).await;
            assert_eq!(s.next().await, "MONITOR + tc");
            assert_eq!(s.next().await, "PRIVMSG tc :no live sessions");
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

        let mut many: Vec<SessionEntry> = (0..MAX_LIST_LINES + 3)
            .map(|i| entry(&format!("s{i}"), "idle"))
            .collect();
        let mut one_shot = entry("ask", "asking");
        one_shot.client = Some("mu ask".to_string());
        many.push(one_shot);
        with_client(&Fixed::of(many), &mut unbounded(), async |s, _| {
            s.register(CAPS, ISUPPORT).await;
            s.send(&format!("{FROM_TC} :list")).await;
            s.next().await;
            for _ in 0..MAX_LIST_LINES {
                assert!(s.next().await.starts_with("PRIVMSG tc :idle "));
            }
            assert_eq!(s.next().await, "PRIVMSG tc :(3 more sessions not shown)");
            // What the list leaves out is still said after the cut.
            assert!(s.next().await.starts_with("PRIVMSG tc :(1 one-shot "));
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
