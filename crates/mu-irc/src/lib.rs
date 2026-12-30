//! The operator's IRC client for mu sessions (spec mu-051 §13).
//!
//! One connection, one nick. This increment (P9) is the status view: the
//! operator asks `list` in a query and gets one line per live session, read
//! from the fleet registry (`mu_sessions` on NATS) the way `mu live-sessions`
//! reads it. A buffer per session, prompting and approving are later
//! increments (P10, P11).
//!
//! Who is answered is decided by ACCOUNT, not nick: the server's `account-tag`
//! on a message says who sent it, and only `[irc] operator` is answered.
//! Session lines carry working directories and the start of prompts, which
//! are the operator's only (spec §13, ruling 5).

pub mod client;
pub mod config;
pub mod view;
