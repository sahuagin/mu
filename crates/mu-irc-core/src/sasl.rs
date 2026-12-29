//! How a connection authenticates: the SASL mechanisms and the redacting
//! wrapper their one secret is held in.

use std::fmt;

/// A credential value that must never be logged. `Debug` redacts it; the plain
/// value is reachable only through [`Secret::expose`], which callers use when
/// they actually authenticate.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    /// Wrap a credential value. Used by config loading and by callers that hold
    /// a password from another source (e.g. constructing a configuration
    /// directly). The value is redacted in `Debug` from this point on.
    pub fn new(value: impl Into<String>) -> Self {
        Secret(value.into())
    }

    /// The secret bytes, for the one place that authenticates. Kept off `Debug`
    /// and `Display` on purpose.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

/// A resolved SASL PLAIN credential pair. Present only when the operator
/// configured SASL; absent means no SASL.
#[derive(Clone, Debug)]
pub struct SaslCreds {
    pub user: String,
    /// Redacting wrapper — never printed by `Debug`.
    pub password: Secret,
}

/// How a connection authenticates, when it does.
///
/// Two mechanisms, for two kinds of connection. The gateway's own connection
/// uses PLAIN with an operator-supplied password. A PUPPET uses EXTERNAL: its
/// credential is the TLS client certificate for its leased slot, so no secret
/// exists to configure, store or leak.
///
/// Verified against Ergo 2.19: certfp matches a FINGERPRINT rather than a
/// chain (self-signed per-slot certs suffice, no CA), and the mapping is one
/// account per certificate — registering a second account on a known
/// fingerprint is refused, and `authzid` must equal `authcid`.
#[derive(Clone, Debug)]
pub enum SaslMethod {
    /// `AUTHENTICATE PLAIN` with a configured user and password.
    Plain(SaslCreds),
    /// `AUTHENTICATE EXTERNAL`: the credential is the TLS client certificate
    /// presented during the handshake, so this variant carries no secret.
    ///
    /// Reached by a leased puppet: `Spawn::leased` (via
    /// `Executor::connect_leased`) hands the slot's credential to the
    /// transport, which builds the client side with it, and the task
    /// registers with EXTERNAL. Nothing else constructs it.
    ///
    /// The account is sent as the authzid rather than `+` deliberately. `+`
    /// would let the server pick whatever account the certificate maps to,
    /// which silently succeeds when a cert has been filed under the wrong slot
    /// name — the puppet would then speak as a different agent's slot. Naming
    /// it makes that case fail loudly, as `authcid and authzid must be the
    /// same`, at connect rather than in a channel.
    External { account: String },
}
