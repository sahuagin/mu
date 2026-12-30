//! `mu-irc-core` — the IRC client plumbing mu's IRC programs share (spec
//! mu-051 §14).
//!
//! It was built inside `mu-irc-gateway` and moved here so the mu-051 IRC client
//! can use it without the gateway's mesh-DM bridge. Nothing in this crate knows
//! about the mesh, NATS, or mu sessions.
//!
//! - [`framing`] — UTF-8-safe PRIVMSG framing within the 512-byte line budget,
//!   with marked continuations, CR/LF injection prevention for the target, the
//!   body and the message id alike, and the `+mu.id` client tag only when
//!   message-tags is negotiated.
//! - [`adapter`] — a single-connection registration/capability state machine
//!   over a small [`adapter::Transport`] seam: CAP negotiation, SASL (PLAIN or
//!   EXTERNAL, refused over cleartext), optional message-tags/account
//!   capabilities, and live `CASEMAPPING`/`CHANNELLEN` from ISUPPORT. It opens
//!   no socket.
//! - [`casemap`] — the server's CASEMAPPING and name folding under it.
//! - [`credential`] — a TLS client certificate and key, loaded and checked to
//!   be a usable pair (what SASL EXTERNAL presents).
//! - [`nick`] — the RFC 2812 nickname grammar, the one check before a nick is
//!   interpolated into a protocol line.
//! - [`sasl`] — the SASL mechanisms a connection can authenticate with, and
//!   the redacting [`sasl::Secret`] a password is held in.
//! - [`transport`] — one TCP connection, TLS by default, split into a line
//!   reader and a bounded line writer; what a server certificate is verified
//!   against ([`transport::TlsTrust`]) and the client certificate presented.

pub mod adapter;
pub mod casemap;
pub mod credential;
pub mod framing;
pub mod nick;
pub mod sasl;
pub mod transport;
