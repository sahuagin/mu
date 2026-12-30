//! `[irc]` in mu's config, as this client reads it.
//!
//! mu-core keeps the section as an opaque value (it does not own it); this
//! module parses it strictly. Anything wrong is refused at startup with the
//! key named, so a bad setting is never a reconnect loop that cannot succeed.
//!
//! The SASL password is read from a file. There is no inline password key:
//! mu's config is a file people paste from, and a secret does not belong in it.

use std::path::{Path, PathBuf};
use std::time::Duration;

use mu_irc_core::adapter::ConnectConfig;
use mu_irc_core::nick::{validate_nick, NickFault};
use mu_irc_core::sasl::{SaslCreds, Secret};
use mu_irc_core::transport::{CaFault, TlsTrust};
use serde::Deserialize;

/// How long one connection attempt (TCP, trust store, TLS) may take.
const DEFAULT_CONNECT_TIMEOUT_SECS: u64 = 20;
/// How long to wait after a lost or failed connection before the next one.
const DEFAULT_RECONNECT_SECS: u64 = 15;

/// The validated `[irc]` section. `Debug` is safe to log: the password is
/// inside [`Secret`], which redacts.
#[derive(Debug, Clone)]
pub struct Settings {
    /// `host:port` of the IRC server.
    pub server: String,
    /// Connect over TLS. Default `true`.
    pub tls: bool,
    /// What the server's certificate is verified against.
    pub trust: TlsTrust,
    /// The nick this client registers as.
    pub nick: String,
    /// The ACCOUNT that is answered. Nobody else is.
    pub operator: String,
    /// SASL PLAIN credentials, when configured.
    pub sasl: Option<SaslCreds>,
    /// How long connecting may take, and then again how long registration
    /// may take once connected.
    pub connect_timeout: Duration,
    pub reconnect: Duration,
}

impl ConnectConfig for Settings {
    fn server(&self) -> &str {
        &self.server
    }
    fn tls(&self) -> bool {
        self.tls
    }
    fn nick(&self) -> &str {
        &self.nick
    }
    fn sasl_plain(&self) -> Option<&SaslCreds> {
        self.sasl.as_ref()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error(
        "mu's config has no [irc] section. mu-irc needs at least:\n\
         [irc]\nserver = \"host:6697\"\nnick = \"mu\"\noperator = \"<your IRC account>\""
    )]
    NoSection,
    /// A wrong type or an unknown key. The section holds no secret (the
    /// password is in a file), so the parser's message is safe to show.
    #[error("[irc] does not parse: {0}")]
    Shape(String),
    #[error("[irc] has no `{0}`")]
    Missing(&'static str),
    #[error("[irc] `nick` cannot be used: {0}")]
    Nick(NickFault),
    #[error(
        "[irc] `operator` must be one IRC account name with no spaces; it is who this client \
         answers"
    )]
    Operator,
    #[error("[irc] `tls_ca_file` {0} cannot be used: {1}")]
    CaFile(PathBuf, CaFault),
    #[error(
        "[irc] sets `tls_system_roots = false` without a `tls_ca_file`, which leaves nothing to \
         verify the server against"
    )]
    NoTrust,
    #[error(
        "[irc] sets `tls = false` with `tls_ca_file` or `tls_system_roots`: a cleartext \
         connection verifies nothing"
    )]
    TrustWithoutTls,
    #[error("[irc] sets `sasl_user` but no `sasl_password_file`")]
    SaslNoPassword,
    #[error("[irc] sets `sasl_password_file` but no `sasl_user`")]
    SaslNoUser,
    #[error("[irc] sets SASL credentials with `tls = false`; a password is only sent over TLS")]
    SaslWithoutTls,
    #[error("cannot read `sasl_password_file` {0}: {1}")]
    PasswordFile(PathBuf, std::io::Error),
    #[error("`sasl_password_file` {0} is empty")]
    PasswordEmpty(PathBuf),
    #[error("[irc] `{0}` must be at least 1")]
    Zero(&'static str),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    server: Option<String>,
    tls: Option<bool>,
    tls_ca_file: Option<String>,
    tls_system_roots: Option<bool>,
    nick: Option<String>,
    operator: Option<String>,
    sasl_user: Option<String>,
    sasl_password_file: Option<String>,
    connect_timeout_secs: Option<u64>,
    reconnect_secs: Option<u64>,
}

fn nonempty(v: Option<String>) -> Option<String> {
    v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

impl Settings {
    /// Parse and validate the `[irc]` section mu-core kept (`Config::irc`).
    pub fn from_section(section: Option<&toml::Value>) -> Result<Self, ConfigError> {
        let section = section.ok_or(ConfigError::NoSection)?;
        let raw: Raw = section
            .clone()
            .try_into()
            .map_err(|e: toml::de::Error| ConfigError::Shape(e.message().to_string()))?;

        let server = nonempty(raw.server).ok_or(ConfigError::Missing("server"))?;
        let nick = nonempty(raw.nick).ok_or(ConfigError::Missing("nick"))?;
        validate_nick(&nick).map_err(ConfigError::Nick)?;
        let operator = nonempty(raw.operator).ok_or(ConfigError::Missing("operator"))?;
        if operator
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
            || operator == "*"
        {
            return Err(ConfigError::Operator);
        }

        let tls = raw.tls.unwrap_or(true);
        let ca_file = nonempty(raw.tls_ca_file);
        let trust = if !tls {
            if ca_file.is_some() || raw.tls_system_roots.is_some() {
                return Err(ConfigError::TrustWithoutTls);
            }
            TlsTrust::system()
        } else {
            let system_roots = raw.tls_system_roots.unwrap_or(true);
            match ca_file {
                Some(f) => TlsTrust::with_ca_file(Path::new(&f), system_roots)
                    .map_err(|e| ConfigError::CaFile(PathBuf::from(f), e))?,
                None if !system_roots => return Err(ConfigError::NoTrust),
                None => TlsTrust::system(),
            }
        };

        let sasl = match (nonempty(raw.sasl_user), nonempty(raw.sasl_password_file)) {
            (None, None) => None,
            (Some(_), None) => return Err(ConfigError::SaslNoPassword),
            (None, Some(_)) => return Err(ConfigError::SaslNoUser),
            (Some(_), Some(_)) if !tls => return Err(ConfigError::SaslWithoutTls),
            (Some(user), Some(file)) => Some(SaslCreds {
                user,
                password: read_password_file(Path::new(&file))?,
            }),
        };

        let secs = |v: Option<u64>, default: u64, key: &'static str| match v {
            Some(0) => Err(ConfigError::Zero(key)),
            Some(n) => Ok(Duration::from_secs(n)),
            None => Ok(Duration::from_secs(default)),
        };
        Ok(Self {
            server,
            tls,
            trust,
            nick,
            operator,
            sasl,
            connect_timeout: secs(
                raw.connect_timeout_secs,
                DEFAULT_CONNECT_TIMEOUT_SECS,
                "connect_timeout_secs",
            )?,
            reconnect: secs(raw.reconnect_secs, DEFAULT_RECONNECT_SECS, "reconnect_secs")?,
        })
    }
}

fn read_password_file(path: &Path) -> Result<Secret, ConfigError> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| ConfigError::PasswordFile(path.to_path_buf(), e))?;
    let pw = raw.trim_end_matches(['\n', '\r']);
    if pw.is_empty() {
        return Err(ConfigError::PasswordEmpty(path.to_path_buf()));
    }
    Ok(Secret::new(pw))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Result<Settings, ConfigError> {
        let v: toml::Value = text.parse().expect("test TOML");
        Settings::from_section(v.get("irc"))
    }

    const MINIMAL: &str =
        "[irc]\nserver = \"irc.example:6697\"\nnick = \"mu\"\noperator = \"tc\"\n";

    #[test]
    fn the_minimal_section_gets_the_defaults() {
        let s = parse(MINIMAL).unwrap();
        assert_eq!(s.server, "irc.example:6697");
        assert_eq!(s.nick, "mu");
        assert_eq!(s.operator, "tc");
        assert!(s.tls);
        assert!(s.trust.system_roots());
        assert!(s.sasl.is_none());
        assert_eq!(s.connect_timeout, Duration::from_secs(20));
        assert_eq!(s.reconnect, Duration::from_secs(15));
    }

    #[test]
    fn a_missing_section_or_key_is_named() {
        assert!(matches!(parse("[mesh]\n"), Err(ConfigError::NoSection)));
        for key in ["server", "nick", "operator"] {
            let text: String = MINIMAL
                .lines()
                .filter(|l| !l.starts_with(key))
                .map(|l| format!("{l}\n"))
                .collect();
            match parse(&text) {
                Err(ConfigError::Missing(k)) => assert_eq!(k, key),
                other => panic!("{key}: {other:?}"),
            }
        }
    }

    #[test]
    fn an_unknown_key_and_a_wrong_type_are_refused() {
        let e = parse(&format!("{MINIMAL}lobby = \"#mu\"\n")).unwrap_err();
        assert!(e.to_string().contains("lobby"), "{e}");
        assert!(matches!(
            parse(&format!("{MINIMAL}tls = \"yes\"\n")),
            Err(ConfigError::Shape(_))
        ));
    }

    #[test]
    fn a_bad_nick_or_operator_is_refused() {
        let text = MINIMAL.replace("\"mu\"", "\"mu bot\"");
        assert!(matches!(parse(&text), Err(ConfigError::Nick(_))));
        let text = MINIMAL.replace("\"tc\"", "\"t c\"");
        assert!(matches!(parse(&text), Err(ConfigError::Operator)));
        // `*` is how a server spells "no account".
        let text = MINIMAL.replace("\"tc\"", "\"*\"");
        assert!(matches!(parse(&text), Err(ConfigError::Operator)));
    }

    #[test]
    fn trust_settings_that_verify_nothing_are_refused() {
        assert!(matches!(
            parse(&format!("{MINIMAL}tls_system_roots = false\n")),
            Err(ConfigError::NoTrust)
        ));
        assert!(matches!(
            parse(&format!("{MINIMAL}tls = false\ntls_system_roots = true\n")),
            Err(ConfigError::TrustWithoutTls)
        ));
        assert!(matches!(
            parse(&format!("{MINIMAL}tls_ca_file = \"/nonexistent/ca.pem\"\n")),
            Err(ConfigError::CaFile(..))
        ));
        let ca = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../mu-irc-core/tests/fixtures/ca.pem"
        );
        let s = parse(&format!(
            "{MINIMAL}tls_ca_file = \"{ca}\"\ntls_system_roots = false\n"
        ))
        .unwrap();
        assert!(!s.trust.system_roots());
        assert_eq!(s.trust.extra_anchors(), 1);
    }

    #[test]
    fn sasl_needs_a_user_a_password_file_and_tls() {
        let dir = std::env::temp_dir().join(format!("mu-irc-cfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let pw = dir.join("pw");
        std::fs::write(&pw, "hunter2\n").unwrap();
        let empty = dir.join("empty");
        std::fs::write(&empty, "\n").unwrap();
        let with = |extra: &str| parse(&format!("{MINIMAL}{extra}"));

        let s = with(&format!(
            "sasl_user = \"mu\"\nsasl_password_file = \"{}\"\n",
            pw.display()
        ))
        .unwrap();
        let creds = s.sasl.as_ref().expect("credentials");
        assert_eq!(creds.user, "mu");
        assert_eq!(creds.password.expose(), "hunter2");
        assert!(!format!("{s:?}").contains("hunter2"), "Debug redacts");

        assert!(matches!(
            with("sasl_user = \"mu\"\n"),
            Err(ConfigError::SaslNoPassword)
        ));
        assert!(matches!(
            with(&format!("sasl_password_file = \"{}\"\n", pw.display())),
            Err(ConfigError::SaslNoUser)
        ));
        assert!(matches!(
            with(&format!(
                "tls = false\nsasl_user = \"mu\"\nsasl_password_file = \"{}\"\n",
                pw.display()
            )),
            Err(ConfigError::SaslWithoutTls)
        ));
        assert!(matches!(
            with(&format!(
                "sasl_user = \"mu\"\nsasl_password_file = \"{}\"\n",
                empty.display()
            )),
            Err(ConfigError::PasswordEmpty(_))
        ));
        assert!(matches!(
            with("sasl_user = \"mu\"\nsasl_password_file = \"/nonexistent/pw\"\n"),
            Err(ConfigError::PasswordFile(..))
        ));
        // An inline password is not a key this section has.
        assert!(matches!(
            with("sasl_user = \"mu\"\nsasl_password = \"hunter2\"\n"),
            Err(ConfigError::Shape(_))
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_zero_timeout_is_refused() {
        assert!(matches!(
            parse(&format!("{MINIMAL}reconnect_secs = 0\n")),
            Err(ConfigError::Zero("reconnect_secs"))
        ));
    }
}
