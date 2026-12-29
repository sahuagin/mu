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

pub mod framing;
