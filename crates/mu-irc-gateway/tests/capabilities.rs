//! Offline capability regression tests: configuration,
//! identity folding, mapping/channel policy, and framing. No network, no IRC
//! client — every check is a pure function of its inputs or a temp file.

use rustls_pki_types::pem::PemObject as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use mu_irc_gateway::config::{
    load, load_irc, validate_nick, ConfigError, GatewayConfig, IrcConfig, MeshConfig,
    PuppetsConfig, NICK_MAX_LEN,
};
use mu_irc_gateway::framing::{
    frame_notice, frame_privmsg, frame_relaymsg, FrameParams, FramingError, CONTINUATION_MARKER,
    LINE_BUDGET,
};
use mu_irc_gateway::mapping::{
    channel_for, fold_nick, human_identity, human_peer, nick_for, nick_for_tailed, peer_alias,
    relayed_nick, resolve_channel, CaseMapping, NickCollision, NickTable, Resolved,
};
use mu_irc_gateway::transport::CaFault;
use mu_peer::PeerId;

/// A distinctive password value: every credential-error diagnostic is asserted
/// NOT to contain it, so a misconfiguration can be logged without leaking.
const SENTINEL: &str = "hunter2-DO-NOT-LEAK-9Z";

/// A distinctive Ed25519 issuer key. `MeshConfig` belongs to `mu-dialogue` and
/// derives `Debug` over this field in plaintext, so anything in THIS crate that
/// prints a mesh config must redact it.
const ISSUER_SENTINEL: &str = "abadcafe-ISSUERKEY-DO-NOT-LEAK-7Q";

/// Write a uniquely named temp file and return its path. Uses Cargo's
/// per-crate integration-test temp dir (`CARGO_TARGET_TMPDIR`), which is inside
/// the writable target directory rather than a possibly-sandboxed `/tmp`.
fn tmp(name: &str, content: &str) -> PathBuf {
    static N: AtomicUsize = AtomicUsize::new(0);
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
    let p = dir.join(format!(
        "mu-irc-gw-{}-{}-{name}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&p, content).unwrap();
    p
}

// ───────────────────────────── Configuration ────────────────────────────────

#[test]
fn minimal_config_applies_defaults() {
    let p = tmp(
        "min.toml",
        r#"
[irc]
server = "irc.example.org:6697"
nick = "mu-gw"
"#,
    );
    let cfg = load_irc(&p).unwrap();
    assert_eq!(cfg.server, "irc.example.org:6697");
    assert_eq!(cfg.nick, "mu-gw");
    assert!(cfg.tls, "tls defaults on");
    assert!(
        cfg.tls_trust.system_roots() && cfg.tls_trust.extra_anchors() == 0,
        "trust defaults to the system store alone"
    );
    assert_eq!(cfg.channel_prefix, "#");
    assert_eq!(cfg.lobby, "#mu");
    assert!(cfg.observe_agent_dms, "observer defaults on");
    assert!(cfg.sasl.is_none(), "no SASL configured");
}

#[test]
fn required_fields_are_enforced() {
    let p = tmp("noserver.toml", "[irc]\nnick = \"x\"\n");
    assert!(matches!(
        load_irc(&p),
        Err(ConfigError::MissingField("server"))
    ));
    let p = tmp("nonick.toml", "[irc]\nserver = \"h:1\"\n");
    assert!(matches!(
        load_irc(&p),
        Err(ConfigError::MissingField("nick"))
    ));
    let p = tmp("nosection.toml", "[other]\nx = 1\n");
    assert!(matches!(load_irc(&p), Err(ConfigError::MissingSection(_))));
}

#[test]
fn puppets_defaults_apply_when_the_table_is_absent() {
    let cfg = load_irc(&tmp(
        "nopuppets.toml",
        "[irc]\nserver=\"h:1\"\nnick=\"n\"\n",
    ))
    .unwrap();
    assert_eq!(cfg.puppets, PuppetsConfig::default());
    assert!(
        !cfg.puppets.enabled,
        "puppets are opt-in: a pool needs slot accounts"
    );
    assert_eq!(cfg.puppets.roles, vec!["cc", "mu"]);
    assert!(
        !cfg.puppets.daemons,
        "bare daemons are channel-only by default (ruling A)"
    );
    assert_eq!(cfg.puppets.max, 16);
    assert_eq!(cfg.puppets.min_age_secs, 60);
    assert_eq!(cfg.puppets.connect_parallelism, 2);
    assert_eq!(cfg.puppets.quit_grace_secs, 3);
    assert_eq!(cfg.puppets.command_queue, 32);
    assert_eq!(cfg.puppets.event_queue, 256);
    assert_eq!(cfg.puppets.join_retry_ms, 250);
}

#[test]
fn puppets_table_loads_and_shows_in_debug() {
    let cfg = load_irc(&tmp(
        "puppets.toml",
        r#"
[irc]
server = "h:1"
nick = "n"

[irc.puppets]
enabled = false
roles = ["cc"]
daemons = true
max = 4
min_age_secs = 5
connect_parallelism = 1
quit_grace_secs = 7
command_queue = 8
event_queue = 64
join_retry_ms = 100
"#,
    ))
    .unwrap();
    assert!(!cfg.puppets.enabled);
    assert_eq!(cfg.puppets.roles, vec!["cc"]);
    assert!(cfg.puppets.daemons);
    assert_eq!(cfg.puppets.max, 4);
    assert_eq!(cfg.puppets.min_age_secs, 5);
    assert_eq!(cfg.puppets.connect_parallelism, 1);
    assert_eq!(cfg.puppets.quit_grace_secs, 7);
    assert_eq!(cfg.puppets.command_queue, 8);
    assert_eq!(cfg.puppets.event_queue, 64);
    assert_eq!(cfg.puppets.join_retry_ms, 100);
    // `--check-config` prints `{config:#?}`: the table is part of what it shows.
    let dbg = format!("{cfg:?}");
    assert!(
        dbg.contains("puppets") && dbg.contains("connect_parallelism: 1"),
        "{dbg}"
    );
}

#[test]
fn puppets_refuse_sasl_keys_with_a_reason_not_a_generic_unknown_field() {
    let p = tmp(
        "puppetsasl.toml",
        &format!(
            "[irc]\nserver=\"h:1\"\nnick=\"n\"\n[irc.puppets]\nsasl_user=\"u\"\nsasl_password=\"{SENTINEL}\"\n"
        ),
    );
    let err = load_irc(&p).unwrap_err();
    assert!(matches!(err, ConfigError::PuppetsSasl(_)), "{err:?}");
    assert_no_secret(&err);
    let text = format!("{err}");
    // The refusal still stands and still states a reason — but the reason
    // changed with slot accounts. Puppets are no longer unauthenticated; they
    // present a client certificate, so a password would still never be used.
    assert!(
        text.contains("client certificate"),
        "the reason should be stated: {text}"
    );
}

#[test]
fn puppets_unknown_and_mistyped_fields_are_named_without_values() {
    let p = tmp(
        "puppetstypo.toml",
        "[irc]\nserver=\"h:1\"\nnick=\"n\"\n[irc.puppets]\nmax = \"sixteen\"\n",
    );
    let err = load_irc(&p).unwrap_err();
    assert!(matches!(err, ConfigError::PuppetsMalformed(_)), "{err:?}");
    let text = format!("{err}");
    assert!(text.contains("`max`") && text.contains("integer"), "{text}");
    assert!(!text.contains("sixteen"), "values never appear: {text}");

    let p = tmp(
        "puppetsunknown.toml",
        "[irc]\nserver=\"h:1\"\nnick=\"n\"\n[irc.puppets]\nenabld = true\n",
    );
    let err = load_irc(&p).unwrap_err();
    assert!(
        format!("{err}").contains("enabld"),
        "the typo should be named: {err}"
    );
}

#[test]
fn puppets_reject_zero_bounds_and_a_human_role() {
    let p = tmp(
        "puppetszero.toml",
        "[irc]\nserver=\"h:1\"\nnick=\"n\"\n[irc.puppets]\nmax = 0\n",
    );
    let err = load_irc(&p).unwrap_err();
    assert!(
        matches!(err, ConfigError::PuppetsInvalid("max", _)),
        "{err:?}"
    );
    assert!(format!("{err}").contains("enabled = false"), "{err}");

    // The QUIT grace: a session's teardown waits up to it, so it is neither
    // nothing nor unbounded.
    for (name, body) in [
        ("puppetsgrace0.toml", "quit_grace_secs = 0"),
        ("puppetsgracehuge.toml", "quit_grace_secs = 3601"),
    ] {
        let p = tmp(
            name,
            &format!("[irc]\nserver=\"h:1\"\nnick=\"n\"\n[irc.puppets]\n{body}\n"),
        );
        let err = load_irc(&p).unwrap_err();
        assert!(
            matches!(
                err,
                ConfigError::PuppetsInvalid("quit_grace_secs", _)
                    | ConfigError::PuppetsGraceTooLong
            ),
            "{body}: {err:?}"
        );
    }
    let p = tmp(
        "puppetsgracemax.toml",
        "[irc]\nserver=\"h:1\"\nnick=\"n\"\n[irc.puppets]\nquit_grace_secs = 3600\n",
    );
    assert_eq!(load_irc(&p).unwrap().puppets.quit_grace_secs, 3600);

    // The lease idle window: an hour by default (a `mu ask` peer stays
    // discoverable that long past its last heartbeat); zero would make every
    // lease evictable the instant it was granted, so it is refused.
    assert_eq!(load_irc(&p).unwrap().puppets.slot_idle_secs, 3600);
    let p = tmp(
        "puppetsidle0.toml",
        "[irc]\nserver=\"h:1\"\nnick=\"n\"\n[irc.puppets]\nslot_idle_secs = 0\n",
    );
    let err = load_irc(&p).unwrap_err();
    assert!(
        matches!(err, ConfigError::PuppetsInvalid("slot_idle_secs", _)),
        "{err:?}"
    );
    let p = tmp(
        "puppetsidle90.toml",
        "[irc]\nserver=\"h:1\"\nnick=\"n\"\n[irc.puppets]\nslot_idle_secs = 90\n",
    );
    assert_eq!(load_irc(&p).unwrap().puppets.slot_idle_secs, 90);
    // …and, like the grace, a ceiling: a window no lease could age past is
    // eviction switched off by one line, so it is refused rather than kept.
    let p = tmp(
        "puppetsidlehuge.toml",
        "[irc]\nserver=\"h:1\"\nnick=\"n\"\n[irc.puppets]\nslot_idle_secs = 604801\n",
    );
    let err = load_irc(&p).unwrap_err();
    assert!(matches!(err, ConfigError::PuppetsIdleTooLong), "{err:?}");
    assert!(format!("{err}").contains("604800"), "{err}");
    let p = tmp(
        "puppetsidlemax.toml",
        "[irc]\nserver=\"h:1\"\nnick=\"n\"\n[irc.puppets]\nslot_idle_secs = 604800\n",
    );
    assert_eq!(load_irc(&p).unwrap().puppets.slot_idle_secs, 604800);

    // The reuse wait: ten seconds by default (a QUIT reaches this connection
    // well inside that); zero would lease a returned slot before the server
    // let the old connection go, and five minutes is the ceiling.
    assert_eq!(load_irc(&p).unwrap().puppets.departure_wait_secs, 10);
    let p = tmp(
        "puppetswait0.toml",
        "[irc]\nserver=\"h:1\"\nnick=\"n\"\n[irc.puppets]\ndeparture_wait_secs = 0\n",
    );
    let err = load_irc(&p).unwrap_err();
    assert!(
        matches!(err, ConfigError::PuppetsInvalid("departure_wait_secs", _)),
        "{err:?}"
    );
    let p = tmp(
        "puppetswait300.toml",
        "[irc]\nserver=\"h:1\"\nnick=\"n\"\n[irc.puppets]\ndeparture_wait_secs = 300\n",
    );
    assert_eq!(load_irc(&p).unwrap().puppets.departure_wait_secs, 300);
    let p = tmp(
        "puppetswait301.toml",
        "[irc]\nserver=\"h:1\"\nnick=\"n\"\n[irc.puppets]\ndeparture_wait_secs = 301\n",
    );
    let err = load_irc(&p).unwrap_err();
    assert!(
        matches!(err, ConfigError::PuppetsDepartureWaitTooLong),
        "{err:?}"
    );
    assert!(format!("{err}").contains("300"), "{err}");

    let p = tmp(
        "puppetshuman.toml",
        "[irc]\nserver=\"h:1\"\nnick=\"n\"\n[irc.puppets]\nroles = [\"cc\", \"human\"]\n",
    );
    let err = load_irc(&p).unwrap_err();
    assert!(
        matches!(err, ConfigError::PuppetsInvalid("roles", _)),
        "{err:?}"
    );
}

#[test]
fn full_sasl_pair_loads_and_debug_redacts() {
    let p = tmp(
        "sasl.toml",
        &format!(
            "[irc]\nserver=\"h:1\"\nnick=\"n\"\nsasl_user=\"acct\"\nsasl_password=\"{SENTINEL}\"\n"
        ),
    );
    let cfg = load_irc(&p).unwrap();
    let sasl = cfg.sasl.as_ref().expect("sasl present");
    assert_eq!(sasl.user, "acct");
    assert_eq!(
        sasl.password.expose(),
        SENTINEL,
        "value reachable to authenticate"
    );
    // But Debug must never surface it.
    let dbg = format!("{cfg:?}");
    assert!(!dbg.contains(SENTINEL), "Debug leaked the password: {dbg}");
    assert!(dbg.contains("redacted"));
}

#[test]
fn sasl_user_without_password_is_rejected() {
    let p = tmp(
        "nouserpw.toml",
        "[irc]\nserver=\"h:1\"\nnick=\"n\"\nsasl_user=\"acct\"\n",
    );
    let err = load_irc(&p).unwrap_err();
    assert!(matches!(err, ConfigError::SaslMissingPassword));
}

#[test]
fn password_without_user_is_rejected_without_leaking() {
    let p = tmp(
        "nopwuser.toml",
        &format!("[irc]\nserver=\"h:1\"\nnick=\"n\"\nsasl_password=\"{SENTINEL}\"\n"),
    );
    let err = load_irc(&p).unwrap_err();
    assert!(matches!(err, ConfigError::SaslMissingUser));
    assert_no_secret(&err);
}

#[test]
fn conflicting_password_sources_are_rejected_without_leaking() {
    let pwfile = tmp("pw.secret", SENTINEL);
    let p = tmp(
        "conflict.toml",
        &format!(
            "[irc]\nserver=\"h:1\"\nnick=\"n\"\nsasl_user=\"acct\"\n\
             sasl_password=\"{SENTINEL}\"\nsasl_password_file=\"{}\"\n",
            pwfile.display()
        ),
    );
    let err = load_irc(&p).unwrap_err();
    assert!(matches!(err, ConfigError::SaslPasswordConflict));
    assert_no_secret(&err);
}

#[test]
fn password_file_is_loaded_and_trimmed() {
    let pwfile = tmp("pw2.secret", &format!("{SENTINEL}\n"));
    let p = tmp(
        "pwfile.toml",
        &format!(
            "[irc]\nserver=\"h:1\"\nnick=\"n\"\nsasl_user=\"acct\"\nsasl_password_file=\"{}\"\n",
            pwfile.display()
        ),
    );
    let cfg = load_irc(&p).unwrap();
    // Trailing newline trimmed; the secret itself is intact.
    assert_eq!(cfg.sasl.unwrap().password.expose(), SENTINEL);
}

#[test]
fn unreadable_password_file_is_rejected_without_leaking() {
    let p = tmp(
        "badpwfile.toml",
        "[irc]\nserver=\"h:1\"\nnick=\"n\"\nsasl_user=\"acct\"\n\
         sasl_password_file=\"/no/such/mu-irc-gw/secret\"\n",
    );
    let err = load_irc(&p).unwrap_err();
    assert!(matches!(err, ConfigError::PasswordFile(_, _)));
    assert_no_secret(&err);
}

#[test]
fn malformed_config_is_rejected() {
    // Unknown key inside [irc].
    let p = tmp(
        "unknown.toml",
        "[irc]\nserver=\"h:1\"\nnick=\"n\"\nbogus=1\n",
    );
    assert!(matches!(load_irc(&p), Err(ConfigError::Malformed(_, _))));
    // Not valid TOML at all.
    let p = tmp("badtoml.toml", "[irc]\nserver = \n");
    assert!(matches!(load_irc(&p), Err(ConfigError::Toml(_, _))));
}

#[test]
fn toml_syntax_errors_never_quote_the_source_line() {
    // `toml::de::Error`'s Display renders an annotated snippet that reproduces
    // the offending source line verbatim. When the offending line IS the
    // password assignment, passing that Display through to the error put the
    // credential into a diagnostic this crate documents as safe to log.
    let cases = [
        // Unterminated string: the fault is on the password line itself.
        format!("[irc]\nsasl_password = \"{SENTINEL}\n"),
        // Fault one line later: the snippet still spans nearby source.
        format!("[irc]\nsasl_password = \"{SENTINEL}\"\nserver = \n"),
        // Junk after an otherwise valid password assignment.
        format!("[irc]\nsasl_password = \"{SENTINEL}\" oops\n"),
    ];
    for (i, text) in cases.iter().enumerate() {
        let p = tmp(&format!("leaky{i}.toml"), text);
        let err = load_irc(&p).unwrap_err();
        assert!(matches!(err, ConfigError::Toml(_, _)), "case {i}: {err:?}");
        assert_no_secret(&err);
        let d = format!("{err}");
        // Still a usable diagnostic: it says where parsing failed...
        assert!(d.contains("line"), "case {i}: no position: {d}");
        // ...on exactly one line, so no snippet can ride along in a log record.
        assert_eq!(d.lines().count(), 1, "case {i}: multi-line: {d}");
    }
}

#[test]
fn gateway_debug_redacts_the_mesh_signing_key() {
    let p = tmp(
        "gwdebug.toml",
        &format!(
            "[irc]\nserver=\"h:1\"\nnick=\"n\"\nsasl_user=\"acct\"\nsasl_password=\"{SENTINEL}\"\n"
        ),
    );
    let irc = load_irc(&p).unwrap();
    let mesh = MeshConfig {
        enabled: true,
        nats_url: "nats://127.0.0.1:4222".to_string(),
        issuer_key: ISSUER_SENTINEL.to_string(),
    };
    // Precondition: the borrowed mesh type really does print its private key.
    // That is exactly why GatewayConfig must not derive Debug.
    assert!(
        format!("{mesh:?}").contains(ISSUER_SENTINEL),
        "precondition: MeshConfig's own Debug shows the key"
    );

    let dbg = format!(
        "{:?}",
        GatewayConfig {
            irc,
            mesh,
            presence: None,
        }
    );
    assert!(
        !dbg.contains(ISSUER_SENTINEL),
        "Debug leaked the mesh signing key: {dbg}"
    );
    assert!(!dbg.contains(SENTINEL), "Debug leaked the password: {dbg}");
    // Redacted, not dropped: the non-secret mesh settings still diagnose.
    assert!(dbg.contains("redacted"), "no redaction marker: {dbg}");
    assert!(
        dbg.contains("nats://127.0.0.1:4222"),
        "mesh url lost: {dbg}"
    );
    assert!(dbg.contains("enabled: true"), "mesh enabled lost: {dbg}");
}

#[test]
fn mesh_loading_is_delegated() {
    // A valid [irc] but no [dialogue.mesh]: the bundled loader must surface the
    // shared mesh loader's error, proving delegation (not a re-implementation).
    let p = tmp("nomesh.toml", "[irc]\nserver=\"h:1\"\nnick=\"n\"\n");
    let err = load(&p, &p).unwrap_err();
    assert!(matches!(err, ConfigError::Mesh(_)));
}

#[test]
fn mesh_loader_diagnostics_never_carry_the_issuer_key() {
    // The shared mesh loader renders serde diagnostics verbatim: an unquoted
    // issuer_key arrives as `invalid type: integer `8675309``. That text must
    // not reach the ConfigError this crate documents as safe to log.
    let numeric = "8675309";
    let p = tmp(
        "meshnum.toml",
        &format!(
            "[irc]\nserver=\"h:1\"\nnick=\"n\"\n[dialogue.mesh]\nenabled=true\nnats_url=\"nats://h:4222\"\nissuer_key={numeric}\n"
        ),
    );
    let err = load(&p, &p).unwrap_err();
    assert!(matches!(err, ConfigError::Mesh(_)), "{err:?}");
    let d = format!("{err}");
    let dbg = format!("{err:?}");
    assert!(!d.contains(numeric), "Display leaked the value: {d}");
    assert!(!dbg.contains(numeric), "Debug leaked the value: {dbg}");
    assert!(d.contains("is malformed"), "kind lost: {d}");
    assert_eq!(d.lines().count(), 1, "multi-line diagnostic: {d}");

    // A syntax error on the key's own line: the whole file is parsed by the
    // [irc] loader first, so it surfaces as the (source-free) Toml variant;
    // whichever loader reports it, the key must not be in it.
    let p = tmp(
        "meshsyntax.toml",
        &format!(
            "[irc]\nserver=\"h:1\"\nnick=\"n\"\n[dialogue.mesh]\nenabled=true\nissuer_key=\"{ISSUER_SENTINEL}\" oops\n"
        ),
    );
    let err = load(&p, &p).unwrap_err();
    assert!(
        matches!(err, ConfigError::Toml(..) | ConfigError::Mesh(_)),
        "{err:?}"
    );
    let d = format!("{err}");
    let dbg = format!("{err:?}");
    assert!(!d.contains(ISSUER_SENTINEL), "Display leaked the key: {d}");
    assert!(
        !dbg.contains(ISSUER_SENTINEL),
        "Debug leaked the key: {dbg}"
    );
    assert_eq!(d.lines().count(), 1, "multi-line diagnostic: {d}");
}

#[test]
fn wrong_typed_fields_never_echo_the_offending_value() {
    // An operator who forgets the quotes writes valid TOML whose value is an
    // integer. serde's own complaint for that is `invalid type: integer
    // `8675309`, expected a string` — which carries the intended password into
    // an error this crate documents as safe to log. The diagnostic must be
    // rebuilt from the field name and the expected type instead.
    let numeric = "8675309";
    let p = tmp(
        "numpw.toml",
        &format!("[irc]\nserver=\"h:1\"\nnick=\"n\"\nsasl_user=\"a\"\nsasl_password={numeric}\n"),
    );
    let err = load_irc(&p).unwrap_err();
    assert!(matches!(err, ConfigError::Malformed(_, _)), "{err:?}");
    let d = format!("{err}");
    let dbg = format!("{err:?}");
    assert!(!d.contains(numeric), "Display leaked the value: {d}");
    assert!(!dbg.contains(numeric), "Debug leaked the value: {dbg}");
    // Still diagnostic: the field and the type it wanted.
    assert!(d.contains("sasl_password"), "no field named: {d}");
    assert!(d.contains("string"), "no expected type: {d}");

    // The same holds for a wrong-typed value that IS a string: a boolean field
    // given the password by mistake must not echo it either.
    let p = tmp(
        "strbool.toml",
        &format!("[irc]\nserver=\"h:1\"\nnick=\"n\"\ntls=\"{SENTINEL}\"\n"),
    );
    let err = load_irc(&p).unwrap_err();
    assert!(matches!(err, ConfigError::Malformed(_, _)), "{err:?}");
    assert_no_secret(&err);
    assert!(format!("{err}").contains("boolean"), "{err}");
}

#[test]
fn unknown_field_diagnostics_name_the_key_but_carry_no_value() {
    let p = tmp(
        "unknownkey.toml",
        &format!("[irc]\nserver=\"h:1\"\nnick=\"n\"\nsasl_pasword=\"{SENTINEL}\"\n"),
    );
    let err = load_irc(&p).unwrap_err();
    assert!(matches!(err, ConfigError::Malformed(_, _)), "{err:?}");
    assert_no_secret(&err);
    assert!(
        format!("{err}").contains("sasl_pasword"),
        "the typo should be named: {err}"
    );
}

#[test]
fn mesh_url_credentials_are_redacted_in_debug() {
    // A NATS URL can carry authentication material in its userinfo, so the
    // "safe to log" Debug must not print it verbatim.
    let irc = load_irc(&tmp(
        "urlredact.toml",
        "[irc]\nserver=\"h:1\"\nnick=\"n\"\n",
    ))
    .unwrap();
    let cases = [
        (
            "nats://user:hunter2-URLPASS-DO-NOT-LEAK@nats.example.org:4222",
            "hunter2-URLPASS-DO-NOT-LEAK",
            "nats://<redacted>@nats.example.org:4222",
        ),
        (
            "nats://T0KEN-DO-NOT-LEAK-4Q@nats.example.org:4222",
            "T0KEN-DO-NOT-LEAK-4Q",
            "nats://<redacted>@nats.example.org:4222",
        ),
        // A comma is legal inside userinfo, so the list must not be split on
        // commas before the userinfo is found: this used to leak "SECRET".
        (
            "nats://user:SECRET-DO-NOT-LEAK,tail@nats.example.org:4222",
            "SECRET-DO-NOT-LEAK",
            "nats://<redacted>@nats.example.org:4222",
        ),
        // An '@' inside the password: no fragment of it survives either.
        (
            "nats://user:p@ss-DO-NOT-LEAK@nats.example.org:4222",
            "ss-DO-NOT-LEAK",
            "@nats.example.org:4222",
        ),
        // A two-URL list with credentials on both; each host stays readable.
        (
            "nats://a:ONE-DO-NOT-LEAK@h1:4222,nats://b:TWO-DO-NOT-LEAK@h2:4222",
            "ONE-DO-NOT-LEAK",
            "nats://<redacted>@h1:4222,nats://<redacted>@h2:4222",
        ),
        // Scheme-less form is accepted by the client, so it is redacted too.
        (
            "user:BARE-DO-NOT-LEAK@nats.example.org:4222",
            "BARE-DO-NOT-LEAK",
            "<redacted>@nats.example.org:4222",
        ),
    ];
    for (url, secret, expected) in cases {
        let cfg = GatewayConfig {
            presence: None,
            irc: irc.clone(),
            mesh: MeshConfig {
                enabled: true,
                nats_url: url.to_string(),
                issuer_key: ISSUER_SENTINEL.to_string(),
            },
        };
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains(secret), "Debug leaked url credential: {dbg}");
        // Redacted, not dropped: host and port still diagnose the connection.
        assert!(dbg.contains(expected), "url over-redacted: {dbg}");
    }
    // A URL with no userinfo is untouched, so the ordinary case still reads.
    let cfg = GatewayConfig {
        presence: None,
        irc,
        mesh: MeshConfig {
            enabled: true,
            nats_url: "nats://127.0.0.1:4222".to_string(),
            issuer_key: ISSUER_SENTINEL.to_string(),
        },
    };
    assert!(format!("{cfg:?}").contains("nats://127.0.0.1:4222"));
}

// ─────────────────────────── Private-CA trust ───────────────────────────────

/// The committed test CA bundle — see `mu-irc-core`'s `tests/fixtures/make-tls-fixtures.sh`.
const CA_PEM: &str = include_str!("../../mu-irc-core/tests/fixtures/ca.pem");

/// Build an `[irc]` section with whatever TLS-trust keys are given.
fn trust_config(name: &str, keys: &str) -> PathBuf {
    tmp(name, &format!("[irc]\nserver=\"h:1\"\nnick=\"n\"\n{keys}"))
}

#[test]
fn a_ca_bundle_is_loaded_and_layered_on_the_system_anchors() {
    let ca = tmp("ca.pem", CA_PEM);
    let p = trust_config(
        "ca-ok.toml",
        &format!("tls_ca_file={:?}\n", ca.display().to_string()),
    );
    let cfg = load_irc(&p).unwrap();
    assert_eq!(cfg.tls_trust.extra_anchors(), 1, "the bundle's one anchor");
    assert_eq!(cfg.tls_trust.ca_file(), Some(ca.as_path()));
    assert!(
        cfg.tls_trust.system_roots(),
        "a private CA is ADDED; the system anchors stay unless told otherwise"
    );

    // …and `tls_system_roots = false` narrows it to the bundle alone.
    let p = trust_config(
        "ca-only.toml",
        &format!(
            "tls_ca_file={:?}\ntls_system_roots=false\n",
            ca.display().to_string()
        ),
    );
    let cfg = load_irc(&p).unwrap();
    assert_eq!(cfg.tls_trust.extra_anchors(), 1);
    assert!(!cfg.tls_trust.system_roots());
}

#[test]
fn a_missing_ca_file_is_a_configuration_error() {
    let missing = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("no-such-ca.pem");
    let p = trust_config(
        "ca-missing.toml",
        &format!("tls_ca_file={:?}\n", missing.display().to_string()),
    );
    let err = load_irc(&p).unwrap_err();
    assert!(
        matches!(&err, ConfigError::TlsCaFile(path, CaFault::Read(_)) if path == &missing),
        "expected a read fault naming the path, got {err:?}"
    );
}

#[test]
fn an_unparsable_ca_file_is_a_configuration_error_that_does_not_echo_it() {
    // A well-formed section header around a body that is not base64: the PEM
    // reader's own Display would render that body verbatim.
    let sentinel = "NOT-BASE64-AND-DO-NOT-ECHO-ME!!";
    let ca = tmp(
        "bad.pem",
        &format!("-----BEGIN CERTIFICATE-----\n{sentinel}\n-----END CERTIFICATE-----\n"),
    );
    let p = trust_config(
        "ca-bad.toml",
        &format!("tls_ca_file={:?}\n", ca.display().to_string()),
    );
    let err = load_irc(&p).unwrap_err();
    assert!(
        matches!(err, ConfigError::TlsCaFile(_, CaFault::NotPem)),
        "expected a parse fault, got {err:?}"
    );
    let (d, dbg) = (format!("{err}"), format!("{err:?}"));
    assert!(!d.contains(sentinel), "Display echoed the file: {d}");
    assert!(!dbg.contains(sentinel), "Debug echoed the file: {dbg}");
}

#[test]
fn an_empty_ca_bundle_is_a_configuration_error() {
    // Empty as in "holds no certificate": both a zero-byte file and one whose
    // only section is something else. Neither can anchor anything.
    for (name, body) in [
        ("empty.pem", ""),
        (
            "keyonly.pem",
            "-----BEGIN PRIVATE KEY-----\nAA==\n-----END PRIVATE KEY-----\n",
        ),
    ] {
        let ca = tmp(name, body);
        let p = trust_config(
            &format!("ca-{name}.toml"),
            &format!("tls_ca_file={:?}\n", ca.display().to_string()),
        );
        let err = load_irc(&p).unwrap_err();
        assert!(
            matches!(err, ConfigError::TlsCaFile(_, CaFault::Empty)),
            "{name}: expected an empty-bundle fault, got {err:?}"
        );
    }
}

#[test]
fn a_trust_store_that_could_never_verify_anything_is_refused() {
    // No system anchors and no bundle is an EMPTY store. Caught at load, where
    // the fix is one line, rather than as a connect failure every 2 seconds.
    let p = trust_config("no-anchors.toml", "tls_system_roots=false\n");
    assert!(matches!(load_irc(&p), Err(ConfigError::NoTrustAnchors)));
}

#[test]
fn trust_settings_on_a_cleartext_connection_are_refused() {
    // A cleartext connection presents no certificate, so these describe
    // verification that cannot happen. Refusing beats ignoring: the operator
    // who wrote them believes the connection is verified.
    let ca = tmp("cleartext-ca.pem", CA_PEM);
    for keys in [
        format!("tls=false\ntls_ca_file={:?}\n", ca.display().to_string()),
        "tls=false\ntls_system_roots=true\n".to_string(),
    ] {
        let p = trust_config("cleartext-trust.toml", &keys);
        assert!(
            matches!(load_irc(&p), Err(ConfigError::TrustWithoutTls)),
            "expected a refusal for `{keys}`"
        );
    }
}

#[test]
fn an_unknown_tls_key_is_still_named_rather_than_silently_ignored() {
    // The new keys join `deny_unknown_fields` and the IRC_FIELDS table, so a
    // near-miss typo is reported instead of quietly disabling verification.
    let p = trust_config("ca-typo.toml", "tls_ca_files=\"/x\"\n");
    let err = load_irc(&p).unwrap_err();
    let text = format!("{err}");
    assert!(
        matches!(err, ConfigError::Malformed(..)) && text.contains("tls_ca_files"),
        "expected the typo to be named, got {text}"
    );
    // And a well-typed key with the wrong TOML type is reported by type.
    let p = trust_config("ca-type.toml", "tls_system_roots=\"yes\"\n");
    let text = format!("{}", load_irc(&p).unwrap_err());
    assert!(
        text.contains("tls_system_roots") && text.contains("boolean"),
        "expected a type complaint, got {text}"
    );
}

/// Assert an error's Display and Debug never contain the sentinel secret.
fn assert_no_secret(err: &ConfigError) {
    let d = format!("{err}");
    let dbg = format!("{err:?}");
    assert!(!d.contains(SENTINEL), "Display leaked secret: {d}");
    assert!(!dbg.contains(SENTINEL), "Debug leaked secret: {dbg}");
}

// ───────────────────────────── Identity folding ─────────────────────────────

#[test]
fn ascii_folding_is_case_only() {
    assert_eq!(fold_nick("Alice", CaseMapping::Ascii), "alice");
    // The rfc1459 "extra" characters are untouched under ascii.
    assert_eq!(fold_nick("A[]\\~", CaseMapping::Ascii), "a[]\\~");
}

#[test]
fn rfc1459_folds_bracket_group() {
    assert_eq!(fold_nick("Nick[]\\~", CaseMapping::Rfc1459), "nick{}|^");
    // Equivalent identities: differ only by IRC-equivalent case.
    assert_eq!(
        fold_nick("Foo[]", CaseMapping::Rfc1459),
        fold_nick("foo{}", CaseMapping::Rfc1459)
    );
    // Genuinely distinct nicks stay distinct.
    assert_ne!(
        fold_nick("foo", CaseMapping::Rfc1459),
        fold_nick("bar", CaseMapping::Rfc1459)
    );
}

#[test]
fn strict_rfc1459_keeps_tilde_and_caret_distinct() {
    // `[ ] \` still fold; `~` does NOT map to `^`.
    assert_eq!(fold_nick("[]\\", CaseMapping::StrictRfc1459), "{}|");
    assert_eq!(fold_nick("~", CaseMapping::StrictRfc1459), "~");
    assert_eq!(fold_nick("^", CaseMapping::StrictRfc1459), "^");
    // `~` and `^` are one identity under rfc1459 but two under strict.
    assert_eq!(
        fold_nick("~", CaseMapping::Rfc1459),
        fold_nick("^", CaseMapping::Rfc1459)
    );
    assert_ne!(
        fold_nick("~", CaseMapping::StrictRfc1459),
        fold_nick("^", CaseMapping::StrictRfc1459)
    );
}

#[test]
fn human_identity_folds_nick_but_not_account() {
    let peer = human_peer("Alice", CaseMapping::Rfc1459);
    assert_eq!(peer.human_nick(), Some("alice"));
    assert_eq!(peer.dm_subject(), "mu.agent.human.alice.dm");

    // Account metadata is kept beside identity, unfolded and unmerged.
    let id = human_identity("Alice", Some("AcctName"), CaseMapping::Rfc1459);
    assert_eq!(id.peer, PeerId::human("alice"));
    assert_eq!(id.account.as_deref(), Some("AcctName"));
    // No account is fine.
    let id = human_identity("Bob", None, CaseMapping::Ascii);
    assert_eq!(id.peer.human_nick(), Some("bob"));
    assert!(id.account.is_none());
}

// ───────────────────────────── Aliases & channels ───────────────────────────

#[test]
fn aliases_cover_every_role_shape() {
    assert_eq!(peer_alias(&PeerId::parse("cc:abc123")), "cc-abc123");
    assert_eq!(peer_alias(&PeerId::parse("mu:daemon7")), "mu-daemon7");
    assert_eq!(
        peer_alias(&PeerId::parse("mu:daemon7:sess2")),
        "mu-daemon7-sess2"
    );
    assert_eq!(peer_alias(&PeerId::human("alice")), "alice");
}

#[test]
fn channels_fit_and_are_deterministic() {
    let peer = PeerId::parse("cc:abc");
    let c = channel_for(&peer, "#", 50).unwrap();
    assert_eq!(c, "#cc-abc");
    // Same peer always maps to the same channel.
    assert_eq!(channel_for(&peer, "#", 50), channel_for(&peer, "#", 50));
}

#[test]
fn long_names_use_a_stable_hash_tail_within_budget() {
    let long = PeerId::mu_session(
        "daemon-with-a-very-long-id",
        "and-an-even-longer-session-name",
    );
    let len = 20;
    let c = channel_for(&long, "#", len).unwrap();
    assert!(c.len() <= len, "channel {c} exceeds CHANNELLEN {len}");
    // Deterministic: same peer, same channel, across calls.
    assert_eq!(channel_for(&long, "#", len), Some(c.clone()));
    // A different session yields a different channel (the hash covers the full
    // id), so distinct long peers do not silently share a channel.
    let other = PeerId::mu_session(
        "daemon-with-a-very-long-id",
        "a-different-long-session-name",
    );
    assert_ne!(channel_for(&other, "#", len), Some(c));
}

#[test]
fn tiny_channel_budget_never_panics() {
    let peer = PeerId::parse("cc:some-longish-id");
    for len in 0..=6 {
        let c = channel_for(&peer, "#", len).unwrap();
        assert!(c.len() <= len, "len {len}: {c:?} too long");
    }
}

#[test]
fn humans_never_get_a_channel() {
    assert_eq!(channel_for(&PeerId::human("alice"), "#", 50), None);
    // And a human is never returned by reverse resolution.
    let peers = vec![PeerId::human("alice"), PeerId::parse("cc:abc")];
    // The human's would-be subject-derived name is not a channel; resolving the
    // cc channel returns only the cc peer.
    let cc_channel = channel_for(&peers[1], "#", 50).unwrap();
    assert_eq!(
        resolve_channel(&cc_channel, &peers, "#", 50, CaseMapping::Rfc1459),
        Resolved::Peer(PeerId::parse("cc:abc"))
    );
}

#[test]
fn reverse_resolution_reports_unknown_and_ambiguous() {
    let p1 = PeerId::parse("cc:abc");
    // Unknown against an empty / non-matching snapshot.
    assert_eq!(
        resolve_channel("#cc-abc", &[], "#", 50, CaseMapping::Rfc1459),
        Resolved::Unknown
    );
    assert_eq!(
        resolve_channel(
            "#cc-abc",
            &[PeerId::parse("mu:d")],
            "#",
            50,
            CaseMapping::Rfc1459
        ),
        Resolved::Unknown
    );
    // Exactly one match.
    assert_eq!(
        resolve_channel(
            "#cc-abc",
            std::slice::from_ref(&p1),
            "#",
            50,
            CaseMapping::Rfc1459
        ),
        Resolved::Peer(p1)
    );
}

#[test]
fn alias_collisions_resolve_as_ambiguous_never_selecting() {
    // Two DISTINCT peers whose aliases collide: `mu:d:s` (role mu, id d, sub s)
    // and `mu:d-s` (role mu, id "d-s") both spell "mu-d-s".
    let a = PeerId::parse("mu:d:s");
    let b = PeerId::parse("mu:d-s");
    assert_eq!(
        peer_alias(&a),
        peer_alias(&b),
        "precondition: aliases collide"
    );
    let channel = channel_for(&a, "#", 50).unwrap();
    assert_eq!(channel, "#mu-d-s");

    let peers = vec![a.clone(), b.clone()];
    match resolve_channel(&channel, &peers, "#", 50, CaseMapping::Rfc1459) {
        Resolved::Ambiguous(hits) => {
            assert!(hits.contains(&a) && hits.contains(&b));
        }
        other => panic!("collision must be ambiguous, got {other:?}"),
    }
}

#[test]
fn resolution_tracks_the_live_snapshot() {
    let p = PeerId::parse("cc:xyz");
    let channel = channel_for(&p, "#", 50).unwrap();
    // Present in the snapshot -> resolves.
    assert_eq!(
        resolve_channel(
            &channel,
            std::slice::from_ref(&p),
            "#",
            50,
            CaseMapping::Rfc1459
        ),
        Resolved::Peer(p.clone())
    );
    // Gone from a later snapshot -> unknown, with no stored roster remembering it.
    assert_eq!(
        resolve_channel(&channel, &[], "#", 50, CaseMapping::Rfc1459),
        Resolved::Unknown
    );
}

#[test]
fn channel_resolution_folds_case_like_the_server() {
    let p = PeerId::parse("cc:Abc");
    assert_eq!(channel_for(&p, "#", 50).as_deref(), Some("#cc-Abc"));
    // A server echoes back whatever case the user typed and treats all of these
    // as one channel, so all of them must reach the same peer.
    for typed in ["#cc-Abc", "#cc-abc", "#CC-ABC", "#Cc-aBc"] {
        assert_eq!(
            resolve_channel(
                typed,
                std::slice::from_ref(&p),
                "#",
                50,
                CaseMapping::Rfc1459
            ),
            Resolved::Peer(p.clone()),
            "{typed} must resolve to the peer"
        );
    }
    // A genuinely different name still does not resolve.
    assert_eq!(
        resolve_channel(
            "#cc-abd",
            std::slice::from_ref(&p),
            "#",
            50,
            CaseMapping::Rfc1459
        ),
        Resolved::Unknown
    );
}

#[test]
fn channel_resolution_honours_rfc1459_bracket_equivalence() {
    let p = PeerId::parse("cc:a[b]");
    assert_eq!(channel_for(&p, "#", 50).as_deref(), Some("#cc-a[b]"));
    // Under rfc1459 `[ ] \` are the "upper case" forms of `{ } |`, for channel
    // names as much as for nicks.
    assert_eq!(
        resolve_channel(
            "#cc-a{b}",
            std::slice::from_ref(&p),
            "#",
            50,
            CaseMapping::Rfc1459
        ),
        Resolved::Peer(p.clone())
    );
    // A server advertising `ascii` folds only letters, so there it is a
    // different channel — proving the mapping is threaded, not assumed.
    assert_eq!(
        resolve_channel(
            "#cc-a{b}",
            std::slice::from_ref(&p),
            "#",
            50,
            CaseMapping::Ascii
        ),
        Resolved::Unknown
    );
}

#[test]
fn channels_colliding_only_under_folding_are_ambiguous() {
    // Two DISTINCT peers whose channels differ only by IRC-equivalent case. The
    // server cannot tell the two channels apart, so neither peer may be picked.
    let a = PeerId::parse("cc:abc");
    let b = PeerId::parse("cc:ABC");
    assert_ne!(
        channel_for(&a, "#", 50),
        channel_for(&b, "#", 50),
        "precondition: the channels are byte-distinct"
    );
    let peers = vec![a.clone(), b.clone()];
    match resolve_channel("#cc-abc", &peers, "#", 50, CaseMapping::Rfc1459) {
        Resolved::Ambiguous(hits) => assert!(hits.contains(&a) && hits.contains(&b)),
        other => panic!("folded collision must be ambiguous, got {other:?}"),
    }

    // The same pair under the bracket rule: ambiguous under rfc1459, and still
    // two separate channels under ascii.
    let l = PeerId::parse("cc:x[y");
    let r = PeerId::parse("cc:x{y");
    let peers = vec![l.clone(), r.clone()];
    assert!(matches!(
        resolve_channel("#cc-x{y", &peers, "#", 50, CaseMapping::Rfc1459),
        Resolved::Ambiguous(_)
    ));
    assert_eq!(
        resolve_channel("#cc-x{y", &peers, "#", 50, CaseMapping::Ascii),
        Resolved::Peer(r)
    );
}

// ───────────────────────────── Puppet nicks ─────────────────────────────────
//
// Design: specs/plans/mu-irc-gateway-v1-puppets.md, "Nick mapping contract"
// (increment 1). Every nick here is checked against the same grammar the
// gateway's own nick must satisfy, because a puppet nick the server would
// answer with `432` is the failure the design exists to rule out.

/// The roles on the fleet today, in the id shapes discovery actually reports.
fn current_roster() -> Vec<PeerId> {
    vec![
        PeerId::parse("cc:f8c8245e-f8ef-4bdc-9e18-45f41c2bf94f"),
        PeerId::parse("cc:c689911a"),
        PeerId::mu_daemon("bb9c4b941bf7d6d1"),
        PeerId::mu_session("bb9c4b941bf7d6d1", "session-1"),
        PeerId::parse("warden:w1:sub.2"),
    ]
}

#[test]
fn every_current_role_yields_a_valid_nick_within_nicklen() {
    for peer in current_roster() {
        let nick = nick_for(&peer, NICK_MAX_LEN).expect("agents get a nick");
        assert!(nick.len() <= NICK_MAX_LEN, "{peer}: {nick} exceeds NICKLEN");
        assert_eq!(
            validate_nick(&nick),
            Ok(()),
            "{peer}: {nick} fails the nick grammar"
        );
        let tailed = nick_for_tailed(&peer, NICK_MAX_LEN).expect("agents get a tailed nick");
        assert!(
            tailed.len() <= NICK_MAX_LEN,
            "{peer}: {tailed} exceeds NICKLEN"
        );
        assert_eq!(
            validate_nick(&tailed),
            Ok(()),
            "{peer}: {tailed} fails the nick grammar"
        );
    }
}

#[test]
fn short_ids_map_to_the_readable_form_the_terrain_probe_used() {
    // `cc-c689911a` is the nick the operator's Ergo answered with 001 Welcome;
    // `cc:c689911a` and `cc.c689911a` got 432.
    assert_eq!(
        nick_for(&PeerId::parse("cc:c689911a"), 32).as_deref(),
        Some("cc-c689911a")
    );
    assert_eq!(
        nick_for(&PeerId::mu_session("bb9c4b941bf7d6d1", "session-1"), 32).as_deref(),
        Some("mu-bb9c4b941bf7d6d1-session-1")
    );
    assert_eq!(
        nick_for(&PeerId::mu_daemon("bb9c4b941bf7d6d1"), 32).as_deref(),
        Some("mu-bb9c4b941bf7d6d1")
    );
}

#[test]
fn a_cc_uuid_session_is_cut_and_tailed_stably() {
    // `cc-<uuid>` is 39 bytes against NICKLEN 32: the id is cut and the peer's
    // 8-hex hash tail appended, so the nick fits, starts readably, and is the
    // same on every run.
    let peer = PeerId::parse("cc:f8c8245e-f8ef-4bdc-9e18-45f41c2bf94f");
    let nick = nick_for(&peer, 32).unwrap();
    assert_eq!(nick.len(), 32);
    assert!(nick.starts_with("cc-f8c8245e"), "{nick}");
    assert_eq!(nick_for(&peer, 32), Some(nick.clone()));
    // The over-budget plain form IS the tailed form: a 433 on it means the
    // agent stays channel-only, per the contract.
    assert_eq!(nick_for_tailed(&peer, 32), Some(nick.clone()));
    // A sibling session differing only in the cut-off part still gets its own
    // nick: the hash covers the whole id.
    let sibling = PeerId::parse("cc:f8c8245e-f8ef-4bdc-9e18-000000000000");
    assert_ne!(nick_for(&sibling, 32), Some(nick));
}

#[test]
fn the_tailed_form_of_a_short_nick_carries_the_tail_within_budget() {
    let peer = PeerId::parse("cc:abc");
    let plain = nick_for(&peer, 32).unwrap();
    let tailed = nick_for_tailed(&peer, 32).unwrap();
    assert_ne!(plain, tailed);
    assert!(tailed.starts_with(&plain), "{tailed} should extend {plain}");
    assert_eq!(tailed.len(), plain.len() + 8);
    assert_eq!(validate_nick(&tailed), Ok(()));
    // Two peers whose plain nicks fold equal get DIFFERENT tailed forms.
    let twin = PeerId::parse("cc:ABC");
    assert_eq!(
        fold_nick(&plain, CaseMapping::Ascii),
        fold_nick(&nick_for(&twin, 32).unwrap(), CaseMapping::Ascii),
        "precondition: plain nicks collide once folded"
    );
    assert_ne!(nick_for_tailed(&twin, 32), Some(tailed));
}

#[test]
fn nick_alphabet_replaces_what_the_server_rejects_and_leads_with_a_letter() {
    // `:` and `.` are the two the operator's Ergo answered with 432; spaces and
    // commas would change what the server parses. All become `-`.
    let nick = nick_for(&PeerId::parse("warden:w.1:sub 2,x"), 32).unwrap();
    assert_eq!(nick, "warden-w-1-sub-2-x");
    assert_eq!(validate_nick(&nick), Ok(()));
    // A role that does not start with a letter is led by one rather than
    // trusted to: the grammar's first character is a letter here by design.
    let nick = nick_for(&PeerId::parse("9bot:x"), 32).unwrap();
    assert!(
        nick.starts_with(|c: char| c.is_ascii_alphabetic()),
        "{nick}"
    );
    assert_eq!(validate_nick(&nick), Ok(()));
    // The nine RFC 2812 specials are ordinary nick characters and survive.
    let nick = nick_for(&PeerId::parse("cc:a[b]c"), 32).unwrap();
    assert_eq!(nick, "cc-a[b]c");
}

#[test]
fn humans_never_get_a_puppet_nick() {
    assert_eq!(nick_for(&PeerId::human("alice"), 32), None);
    assert_eq!(nick_for_tailed(&PeerId::human("alice"), 32), None);
}

#[test]
fn tiny_nicklen_never_panics_stays_in_budget_and_keeps_the_lead_letter() {
    // Below the RFC's minimum NICKLEN of 9 no real server lives, but the rule
    // must still hold there: the tail shrinks before the leading letter does,
    // so a nick is never digit-led (a `432`, not a `433`). Several peers, so
    // hashes that start with a digit are certainly among them.
    let peers: Vec<PeerId> = (0..24)
        .map(|i| PeerId::parse(&format!("cc:some-longish-id-{i}")))
        .collect();
    for peer in &peers {
        for len in 1..=10 {
            for nick in [
                nick_for(peer, len).unwrap(),
                nick_for_tailed(peer, len).unwrap(),
            ] {
                assert!(nick.len() <= len, "len {len}: {nick:?} too long");
                assert_eq!(validate_nick(&nick), Ok(()), "len {len}: {nick:?} invalid");
            }
        }
        // NICKLEN 0 has no valid nick; the answer is empty, not a panic.
        assert_eq!(nick_for(peer, 0).as_deref(), Some(""));
        assert_eq!(nick_for_tailed(peer, 0).as_deref(), Some(""));
    }
    // At exactly the tail's own length the lead letter still wins a byte.
    let n = nick_for_tailed(&peers[0], 8).unwrap();
    assert_eq!(n.len(), 8);
    assert!(n.starts_with('c'), "{n}");
}

#[test]
fn relayed_identity_uses_the_advertised_separator() {
    assert_eq!(relayed_nick("cc-c689911a", "/"), "cc-c689911a/mu");
}

#[test]
fn nick_table_resolves_by_table_folds_under_casemapping_and_refuses_collisions() {
    let a = PeerId::parse("cc:abc");
    let b = PeerId::parse("cc:ABC");
    let mut t = NickTable::new(CaseMapping::Rfc1459);
    t.insert("cc-abc", a.clone()).unwrap();
    // Reverse resolution is by table: the spelling the server uses, any case.
    assert_eq!(t.resolve("CC-ABC"), Some(&a));
    assert_eq!(t.nick_of(&a), Some("cc-abc"));
    assert!(t.is_owned("Cc-Abc"));
    // A stranger or a human is simply not in the table.
    assert_eq!(t.resolve("alice"), None);
    assert!(!t.is_owned("alice"));
    // A second peer whose nick folds equal is refused, naming the holder —
    // the pool then registers the tailed form instead.
    assert_eq!(
        t.insert("cc-ABC", b.clone()),
        Err(NickCollision::HeldBy(a.clone()))
    );
    // Re-inserting the holder's own nick is idempotent — and a case-only
    // rename the server accepted is the same identity with a new spelling,
    // which `nick_of` must now report.
    assert_eq!(t.insert("cc-abc", a.clone()), Ok(()));
    assert_eq!(t.insert("CC-Abc", a.clone()), Ok(()));
    assert_eq!(t.nick_of(&a), Some("CC-Abc"));
    assert_eq!(t.len(), 1);
    // A peer cannot silently hold two nicks; the refusal names the spelling
    // it currently holds.
    assert_eq!(
        t.insert("cc-abc-tail", a.clone()),
        Err(NickCollision::PeerHasNick("CC-Abc".to_string()))
    );
    assert_eq!(t.len(), 1);
    assert_eq!(t.remove_peer(&a).as_deref(), Some("CC-Abc"));
    assert!(t.is_empty());
    assert_eq!(t.insert("cc-ABC", b.clone()), Ok(()));
    assert_eq!(t.resolve("cc-abc"), Some(&b));
}

#[test]
fn nick_table_refolds_from_wire_spellings_on_casemapping_change() {
    // The SelfNick lesson: `gw[` folds to `gw{` under rfc1459 and stays `gw{`
    // if re-folded under ascii, while the real nick now folds to `gw[`.
    // The table re-derives from the wire spelling, so it keeps recognizing
    // the nick the server actually uses.
    let a = PeerId::parse("cc:a[b");
    let mut t = NickTable::new(CaseMapping::Rfc1459);
    t.insert("cc-a[b", a.clone()).unwrap();
    assert_eq!(
        t.resolve("cc-a{b"),
        Some(&a),
        "rfc1459: [ and {{ are one nick"
    );
    let dropped = t.set_casemapping(CaseMapping::Ascii);
    assert!(dropped.is_empty());
    assert_eq!(t.resolve("cc-a[b"), Some(&a));
    assert_eq!(t.resolve("cc-a{b"), None, "ascii: [ and {{ are distinct");
    // Two entries distinct under ascii that collide under rfc1459: the change
    // keeps one deterministically and returns the other for re-registration.
    let b = PeerId::parse("cc:a{b");
    t.insert("cc-a{b", b.clone()).unwrap();
    let dropped = t.set_casemapping(CaseMapping::Rfc1459);
    assert_eq!(dropped, vec![("cc-a{b".to_string(), b)]);
    assert_eq!(t.len(), 1);
    assert_eq!(t.resolve("cc-a{b"), Some(&a));
    // The owned set is what membership subtracts from human presence.
    let owned: Vec<&str> = t.owned_folded().collect();
    assert_eq!(owned, vec!["cc-a{b"]);
}

// ───────────────────────────────── Framing ──────────────────────────────────

/// Reassemble a framed message back to its original body, given the fixed
/// prefix each line carries. Every non-final line ends with the continuation
/// marker, which is stripped before concatenation.
fn reassemble(lines: &[String], prefix: &str) -> String {
    let mut out = String::new();
    for (i, line) in lines.iter().enumerate() {
        let body = line
            .strip_prefix(prefix)
            .and_then(|l| l.strip_suffix("\r\n"))
            .expect("line has the expected prefix and CRLF");
        if i + 1 < lines.len() {
            out.push_str(
                body.strip_suffix(CONTINUATION_MARKER)
                    .expect("marked continuation"),
            );
        } else {
            out.push_str(body);
        }
    }
    out
}

#[test]
fn short_message_is_one_line_with_crlf() {
    let params = FrameParams {
        target: "#chan",
        mesh_id: None,
        message_tags: false,
    };
    let lines = frame_privmsg(&params, "hello world").unwrap();
    assert_eq!(lines, vec!["PRIVMSG #chan :hello world\r\n".to_string()]);
}

#[test]
fn tag_is_emitted_only_when_negotiated() {
    let id = "01HXQ";
    // Negotiated + id present -> tag on the wire.
    let p = FrameParams {
        target: "#c",
        mesh_id: Some(id),
        message_tags: true,
    };
    let lines = frame_privmsg(&p, "hi").unwrap();
    assert_eq!(lines, vec!["@+mu.id=01HXQ PRIVMSG #c :hi\r\n".to_string()]);
    // Not negotiated -> no tag, even with an id.
    let p = FrameParams {
        target: "#c",
        mesh_id: Some(id),
        message_tags: false,
    };
    assert_eq!(
        frame_privmsg(&p, "hi").unwrap(),
        vec!["PRIVMSG #c :hi\r\n".to_string()]
    );
    // Negotiated but no id -> no tag.
    let p = FrameParams {
        target: "#c",
        mesh_id: None,
        message_tags: true,
    };
    assert_eq!(
        frame_privmsg(&p, "hi").unwrap(),
        vec!["PRIVMSG #c :hi\r\n".to_string()]
    );
}

#[test]
fn exact_512_byte_boundary() {
    let params = FrameParams {
        target: "#x",
        mesh_id: None,
        message_tags: false,
    };
    let prefix = "PRIVMSG #x :";
    let overhead = prefix.len() + 2; // + CRLF
    let fit = 512 - overhead;
    // A body that exactly fills the budget is one line of exactly 512 bytes.
    let body: String = "a".repeat(fit);
    let lines = frame_privmsg(&params, &body).unwrap();
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0].len(), 512);
    // One byte more spills to a second line; nothing is lost.
    let body: String = "a".repeat(fit + 1);
    let lines = frame_privmsg(&params, &body).unwrap();
    assert!(lines.len() >= 2);
    for l in &lines {
        assert!(l.len() <= 512, "line over budget: {}", l.len());
    }
    assert_eq!(reassemble(&lines, prefix), body);
}

#[test]
fn long_multibyte_message_splits_on_char_boundaries_without_loss() {
    let params = FrameParams {
        target: "#u",
        mesh_id: Some("01ID"),
        message_tags: true,
    };
    let prefix = "@+mu.id=01ID PRIVMSG #u :";
    // 4-byte scalars so a naive byte split would land mid-character; 400 of them
    // is ~1600 bytes, several lines.
    let body: String = "😀".repeat(400);
    let lines = frame_privmsg(&params, &body).unwrap();
    assert!(lines.len() >= 3);
    for l in &lines {
        assert!(l.len() <= 512, "line over budget: {}", l.len());
        // Each line is valid UTF-8 by construction (it is a String); the strong
        // check is lossless reassembly.
    }
    assert_eq!(
        reassemble(&lines, prefix),
        body,
        "content lost across split"
    );
}

#[test]
fn cr_lf_and_nul_injection_is_refused() {
    let params = FrameParams {
        target: "#c",
        mesh_id: None,
        message_tags: false,
    };
    for bad in ["a\r\nQUIT", "line1\nline2", "nul\0here", "\r"] {
        assert_eq!(
            frame_privmsg(&params, bad),
            Err(FramingError::ControlChar),
            "body {bad:?} must be refused"
        );
    }
    // A control character in the target is refused too.
    let params = FrameParams {
        target: "#c\r\nJOIN #evil",
        mesh_id: None,
        message_tags: false,
    };
    assert_eq!(frame_privmsg(&params, "hi"), Err(FramingError::ControlChar));
}

#[test]
fn empty_target_and_impossible_budget_are_errors() {
    let params = FrameParams {
        target: "",
        mesh_id: None,
        message_tags: false,
    };
    assert_eq!(frame_privmsg(&params, "hi"), Err(FramingError::EmptyTarget));
    // A target so long the overhead alone blows the 512-byte budget.
    let huge = "#".to_string() + &"z".repeat(600);
    let params = FrameParams {
        target: &huge,
        mesh_id: None,
        message_tags: false,
    };
    assert_eq!(
        frame_privmsg(&params, "hi"),
        Err(FramingError::BudgetTooSmall)
    );
}

#[test]
fn hostile_mesh_ids_cannot_inject_a_second_command_or_tag() {
    // The mesh id is attacker-influenced: `DmEnvelope.id` is an unrestricted
    // String that reaches framing verbatim, and it used to be interpolated raw
    // into the `@+mu.id=` tag. Each of these is a real injection shape.
    let cases = [
        "01H\r\nQUIT :owned",   // a whole second command
        "01H\nPRIVMSG evil :x", // a bare LF second command
        "01H ",                 // a space ends the tag list
        "01H QUIT",             // ...and hands the rest to the parser
        "01H;evil",             // a second tag
        "01H\\",                // an escape that would eat the separator
        "01H\\r\\nQUIT",        // an already-escaped-looking id
    ];
    for id in cases {
        let p = FrameParams {
            target: "#c",
            mesh_id: Some(id),
            message_tags: true,
        };
        let lines = frame_privmsg(&p, "hi").unwrap_or_else(|e| panic!("id {id:?}: {e}"));
        assert_eq!(lines.len(), 1, "id {id:?} produced {} lines", lines.len());
        let line = &lines[0];

        // Exactly one command: one CRLF, and it terminates the line.
        assert!(line.ends_with("\r\n"), "id {id:?}: {line:?}");
        assert_eq!(
            line.matches("\r\n").count(),
            1,
            "id {id:?} produced a second command: {line:?}"
        );
        assert!(
            !line[..line.len() - 2].contains(['\r', '\n', '\0']),
            "id {id:?} left a raw separator: {line:?}"
        );
        // Exactly one tag, and the single command after it is untouched: the
        // escaped id stays wholly inside the tag, before the first real space,
        // however much it looks like a command.
        let (tag, rest) = line.split_once(' ').expect("tag then command");
        assert!(tag.starts_with("@+mu.id="), "id {id:?}: {tag:?}");
        assert!(
            !tag.contains(';'),
            "id {id:?} injected a second tag: {tag:?}"
        );
        assert_eq!(rest, "PRIVMSG #c :hi\r\n", "id {id:?}: {rest:?}");
    }
}

#[test]
fn unrepresentable_mesh_ids_are_refused_not_mangled() {
    // A NUL has no IRCv3 tag escape at all, and a character outside the safe id
    // grammar has none either — both are refused rather than guessed at.
    for id in [
        "01H\0QUIT",             // NUL: no escape exists
        "\0",                    // ...even alone
        "01H;account=root",      // `=` is outside the safe id grammar
        "01H\nPRIVMSG #evil :x", // so is `#`, even where the LF would escape
        "01H\u{1}",              // a stray control character
        "01H\u{a0}",             // and anything non-ASCII
    ] {
        let p = FrameParams {
            target: "#c",
            mesh_id: Some(id),
            message_tags: true,
        };
        assert_eq!(
            frame_privmsg(&p, "hi"),
            Err(FramingError::UnsafeMeshId),
            "id {id:?} must be refused"
        );
    }
    // Refusing the TAG never refuses the message: the same body frames fine
    // when the caller drops the tag, which is the documented fallback.
    let p = FrameParams {
        target: "#c",
        mesh_id: Some("01H\0QUIT"),
        message_tags: false,
    };
    assert_eq!(
        frame_privmsg(&p, "hi").unwrap(),
        vec!["PRIVMSG #c :hi\r\n".to_string()]
    );
    // An ordinary ULID-shaped id is untouched by any of this.
    let p = FrameParams {
        target: "#c",
        mesh_id: Some("01J9ZC4M8QK7XW2V5N3B6TYRHD"),
        message_tags: true,
    };
    assert_eq!(
        frame_privmsg(&p, "hi").unwrap(),
        vec!["@+mu.id=01J9ZC4M8QK7XW2V5N3B6TYRHD PRIVMSG #c :hi\r\n".to_string()]
    );
}

#[test]
fn the_escaped_mesh_id_is_what_the_line_budget_counts() {
    // Every character of this id doubles under escaping. Budgeting the RAW id
    // would under-count the prefix by 100 bytes and push lines past 512.
    let id = " ".repeat(100);
    let params = FrameParams {
        target: "#c",
        mesh_id: Some(&id),
        message_tags: true,
    };
    let body = "b".repeat(600);
    let lines = frame_privmsg(&params, &body).unwrap();
    assert!(lines.len() >= 2, "expected a split");
    for l in &lines {
        assert!(l.len() <= 512, "line over budget: {}", l.len());
    }
    // The prefix really is the escaped form, and nothing was lost splitting it.
    let prefix = format!("@+mu.id={} PRIVMSG #c :", r"\s".repeat(100));
    assert_eq!(reassemble(&lines, &prefix), body);
}

#[test]
fn empty_body_is_a_single_empty_privmsg() {
    let params = FrameParams {
        target: "#c",
        mesh_id: None,
        message_tags: false,
    };
    assert_eq!(
        frame_privmsg(&params, "").unwrap(),
        vec!["PRIVMSG #c :\r\n".to_string()]
    );
}

#[test]
fn multi_target_and_parameter_delimiters_in_the_target_are_refused() {
    // Neither of these injects a second command, so the CR/LF check passes
    // them — but each changes what the message means. `#a,#b` is an IRC target
    // LIST, delivering a body meant for one channel to two; `#chan :x` ends the
    // target parameter early, so `x` becomes the trailing payload and the real
    // body is appended after it.
    for bad in [
        "#a,#b",
        "#chan :x",
        "#chan extra",
        ":#chan",
        "alice,bob",
        " #chan",
    ] {
        let params = FrameParams {
            target: bad,
            mesh_id: None,
            message_tags: false,
        };
        assert_eq!(
            frame_privmsg(&params, "secret"),
            Err(FramingError::InvalidTarget),
            "target {bad:?} must be refused"
        );
    }
    // Ordinary channel and nick targets are unaffected.
    for good in ["#chan", "alice", "#mu-agents-cc", "guest[1]"] {
        let params = FrameParams {
            target: good,
            mesh_id: None,
            message_tags: false,
        };
        assert_eq!(
            frame_privmsg(&params, "hi").unwrap(),
            vec![format!("PRIVMSG {good} :hi\r\n")],
            "target {good:?} must frame"
        );
    }
}

// ───────────────────── Slot accounts: the leased pool's config ──────────────
//
// Puppets stop connecting anonymously and lease a pre-registered account,
// authenticating by client certificate. Verified against Ergo 2.19: certfp
// matches a fingerprint rather than a chain, and the mapping is one account
// per certificate — `authzid` must equal `authcid`, so a shared cert cannot
// assume another slot.

#[test]
fn slot_defaults_are_one_pool_not_one_per_role() {
    let cfg = PuppetsConfig::default();
    assert_eq!(cfg.slot_prefix, "cc");
    assert!(cfg.slot_certs_dir.is_none(), "unprovisioned by default");
    // One pool sized by `max`, because `max` is Ergo's per-IP connection
    // limit: two pools of that size could not both connect.
    assert_eq!(cfg.slot_accounts().len(), cfg.max);
    assert_eq!(cfg.slot_account(1), "cc-1");
    assert_eq!(cfg.slot_account(16), "cc-16");
}

#[test]
fn a_slot_prefix_that_cannot_form_a_nick_is_refused() {
    let p = tmp(
        "badprefix.toml",
        "[irc]\nserver = \"h:1\"\nnick = \"mu-gw\"\n\n[irc.puppets]\nslot_prefix = \"#nope\"\n",
    );
    let err =
        load_irc(&p).expect_err("a prefix that cannot make a legal nick is a misconfiguration");
    assert!(
        matches!(&err, ConfigError::PuppetsSlotNick(name, _) if name == "#nope-1"),
        "names the account it could not form: {err}"
    );
}

#[test]
fn a_prefix_that_only_the_low_slots_fit_is_refused() {
    // Slot 1 is NOT the test. A 30-character prefix makes `<prefix>-1` exactly
    // NICK_MAX_LEN and `<prefix>-16` two over it, so validating slot 1 alone
    // would boot a pool whose last seven slots cannot register.
    let prefix = "c".repeat(NICK_MAX_LEN - 2);
    assert_eq!(prefix.len() + 2, NICK_MAX_LEN, "slot 1 fits exactly");
    validate_nick(&format!("{prefix}-1")).expect("slot 1 really is legal on its own");
    let p = tmp(
        "longprefix.toml",
        &format!(
            "[irc]\nserver = \"h:1\"\nnick = \"mu-gw\"\n\n[irc.puppets]\nslot_prefix = \"{prefix}\"\n"
        ),
    );
    let err = load_irc(&p).expect_err("the highest slot is over the nick limit");
    let msg = err.to_string();
    assert!(
        matches!(&err, ConfigError::PuppetsSlotNick(name, _) if *name == format!("{prefix}-16")),
        "names the slot that does not fit, not slot 1: {msg}"
    );
    assert!(
        msg.contains("shorten `slot_prefix`") && msg.contains("lower `max`"),
        "says how to fix it, both ways: {msg}"
    );
    // Lowering `max` to where every name fits is one of the two fixes offered,
    // so it has to actually work.
    let p = tmp(
        "longprefix-ok.toml",
        &format!(
            "[irc]\nserver = \"h:1\"\nnick = \"mu-gw\"\n\n[irc.puppets]\nmax = 9\nslot_prefix = \"{prefix}\"\n"
        ),
    );
    assert!(load_irc(&p).is_ok(), "nine slots all fit");
}

/// Two DISTINCT self-signed slot credentials, the shape a real slot account is
/// provisioned with (certfp matches a fingerprint, not a chain, so no CA is
/// involved). Distinct because one fingerprint maps to one account: a pool
/// sharing a certificate is a misconfiguration, and a test below proves it is
/// refused. See `mu-irc-core`'s `tests/fixtures/make-tls-fixtures.sh`.
const SLOT_PEM: [&str; 2] = [
    include_str!("../../mu-irc-core/tests/fixtures/slot-a.pem"),
    include_str!("../../mu-irc-core/tests/fixtures/slot-b.pem"),
];
const SLOT_KEY_PEM: [&str; 2] = [
    include_str!("../../mu-irc-core/tests/fixtures/slot-a.key.pem"),
    include_str!("../../mu-irc-core/tests/fixtures/slot-b.key.pem"),
];
/// A leaf whose key is not in the fixtures — what a cert/key pair crossed
/// between two slots looks like.
const OTHER_CERT_PEM: &str = include_str!("../../mu-irc-core/tests/fixtures/ca.pem");

/// A private slot directory for one test, provisioned with `slots` complete
/// and mutually distinct credentials. At most two, which is all any test here
/// needs and all the fixtures provide.
fn slot_dir(name: &str, slots: usize) -> PathBuf {
    assert!(slots <= SLOT_PEM.len(), "only {} fixtures", SLOT_PEM.len());
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("slots-{name}"));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(&dir).unwrap();
    for n in 1..=slots {
        std::fs::write(dir.join(format!("cc-{n}.crt")), SLOT_PEM[n - 1]).unwrap();
        std::fs::write(dir.join(format!("cc-{n}.key")), SLOT_KEY_PEM[n - 1]).unwrap();
    }
    dir
}

fn load_with_slots(name: &str, dir: &std::path::Path) -> Result<IrcConfig, ConfigError> {
    let p = tmp(
        &format!("{name}.toml"),
        &format!(
            "[irc]\nserver = \"h:1\"\nnick = \"mu-gw\"\n\n[irc.puppets]\nmax = 2\nslot_certs_dir = \"{}\"\n",
            dir.display()
        ),
    );
    load_irc(&p)
}

#[test]
fn a_provisioned_pool_missing_a_certificate_refuses_to_start() {
    // Invariant 7: fail fast on a misconfiguration, and say what to do. A pool
    // that cannot authenticate must not boot and then fail one registration at
    // a time, with the cause a long way from the symptom.
    let dir = slot_dir("missing", 2);
    std::fs::remove_file(dir.join("cc-2.key")).unwrap();
    let err = load_with_slots("slots", &dir).expect_err("a missing slot key must refuse");
    let msg = err.to_string();
    assert!(msg.contains("cc-2.key"), "names the missing path: {msg}");
    assert!(
        msg.contains("is missing"),
        "says what is wrong with it: {msg}"
    );
    assert!(
        msg.contains("NS CERT ADD") && msg.contains("unset"),
        "says how to fix it, both ways: {msg}"
    );
    // Completing the pool makes it load.
    std::fs::write(dir.join("cc-2.key"), SLOT_KEY_PEM[1]).unwrap();
    let cfg = load_with_slots("slots", &dir).expect("a complete pool loads");
    assert_eq!(cfg.puppets.slot_certs_dir.as_ref(), Some(&dir));
    let (crt, key) = cfg.puppets.slot_cert("cc-2").expect("provisioned");
    assert!(crt.ends_with("cc-2.crt") && key.ends_with("cc-2.key"));
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_slot_credential_that_is_not_usable_pem_refuses_to_start() {
    // `is_file` is not a check. Every file below exists and is readable, and
    // every one of them fails at CONNECT — which is the distance between cause
    // and symptom the load-time parse exists to close. The message has to name
    // the file and say which way it is unusable.
    let cases: [(&str, &[u8], &str); 4] = [
        ("cc-2.crt", b"", "holds no PEM certificate"),
        (
            "cc-2.crt",
            b"not a certificate\n",
            "holds no PEM certificate",
        ),
        // The halves swapped: both files parse as PEM, neither holds what the
        // extension promises.
        (
            "cc-2.crt",
            SLOT_KEY_PEM[1].as_bytes(),
            "holds no PEM certificate",
        ),
        (
            "cc-2.key",
            SLOT_PEM[1].as_bytes(),
            "holds no PEM private key",
        ),
    ];
    for (i, (name, bytes, phrase)) in cases.iter().enumerate() {
        let dir = slot_dir(&format!("badpem-{i}"), 2);
        std::fs::write(dir.join(name), bytes).unwrap();
        let err = load_with_slots(&format!("badpem-{i}"), &dir)
            .expect_err("an unusable credential must refuse");
        let msg = err.to_string();
        assert!(msg.contains(name), "names the file: {msg}");
        assert!(msg.contains(phrase), "expected `{phrase}`, got: {msg}");
        std::fs::remove_dir_all(&dir).ok();
    }
}

#[test]
fn a_truncated_slot_certificate_refuses_to_start() {
    // A half-written PEM is the one failure mode a `BEGIN`-counting check
    // would wave through.
    let dir = slot_dir("truncated", 2);
    let half = &SLOT_PEM[1][..SLOT_PEM[1].len() / 2];
    std::fs::write(dir.join("cc-2.crt"), half).unwrap();
    let err = load_with_slots("truncated", &dir).expect_err("a truncated certificate must refuse");
    let msg = err.to_string();
    assert!(msg.contains("cc-2.crt"), "names the file: {msg}");
    assert!(
        msg.contains("is not usable PEM") || msg.contains("holds no PEM certificate"),
        "says it cannot be parsed: {msg}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_credential_that_is_pem_but_not_a_credential_refuses_to_start() {
    // PEM armour is not the check. Each of these is well-formed PEM with the
    // right header and passes an envelope-only reader; none of them can
    // authenticate anything, and all three failed only at connect before the
    // load path built the real `CertifiedKey`.
    let armoured_garbage = "-----BEGIN CERTIFICATE-----\nAQID\n-----END CERTIFICATE-----\n";
    let armoured_key_garbage = "-----BEGIN PRIVATE KEY-----\nAQID\n-----END PRIVATE KEY-----\n";
    let cases: [(&str, &str, &str); 3] = [
        (
            "cc-2.crt",
            armoured_garbage,
            "is PEM-wrapped but is not a certificate",
        ),
        (
            "cc-2.key",
            armoured_key_garbage,
            "is not a private key this build can sign with",
        ),
        // A certificate and a key that are each perfectly valid but are not a
        // PAIR. This is the mistake that provisioning sixteen slots by hand
        // actually produces, and both files parse.
        (
            "cc-2.crt",
            OTHER_CERT_PEM,
            "are not a pair: their public keys differ",
        ),
    ];
    for (i, (name, body, phrase)) in cases.iter().enumerate() {
        let dir = slot_dir(&format!("badcred-{i}"), 2);
        std::fs::write(dir.join(name), body).unwrap();
        let err = load_with_slots(&format!("badcred-{i}"), &dir)
            .expect_err("a credential that cannot authenticate must refuse");
        let msg = err.to_string();
        assert!(msg.contains(name), "names the file: {msg}");
        assert!(msg.contains(phrase), "expected `{phrase}`, got: {msg}");
        std::fs::remove_dir_all(&dir).ok();
    }
}

#[test]
#[cfg(unix)]
fn a_credential_that_is_present_but_unreadable_is_not_reported_as_missing() {
    // "Is missing" sends the operator to generate a replacement certificate
    // and register its fingerprint. For a credential that is sitting right
    // there and merely cannot be read, that is the wrong job entirely — so an
    // io error has to survive as itself, the way the CA loader keeps its
    // `CaFault::Read`.
    //
    // Both cases below are uid-independent on purpose: a permission test
    // passes for the wrong reason when the suite happens to run as root.
    let dir = slot_dir("unreadable", 2);
    // A DIRECTORY where the certificate should be: stat succeeds, and the file
    // is neither absent nor readable as a credential.
    std::fs::remove_file(dir.join("cc-2.crt")).unwrap();
    std::fs::create_dir(dir.join("cc-2.crt")).unwrap();
    let err = load_with_slots("unreadable", &dir).expect_err("a directory is not a credential");
    let msg = err.to_string();
    assert!(msg.contains("cc-2.crt"), "names the path: {msg}");
    assert!(
        msg.contains("is not a file"),
        "says what it actually is: {msg}"
    );
    assert!(
        !msg.contains("is missing"),
        "it is not missing, and saying so sends the operator to the wrong fix: {msg}"
    );
    std::fs::remove_dir_all(&dir).ok();

    // A symlink loop: `metadata` fails with ELOOP, which is neither NotFound
    // nor anything the operator fixes by re-provisioning.
    let dir = slot_dir("loop", 2);
    std::fs::remove_file(dir.join("cc-2.key")).unwrap();
    std::os::unix::fs::symlink(dir.join("cc-2.loop"), dir.join("cc-2.key")).unwrap();
    std::os::unix::fs::symlink(dir.join("cc-2.key"), dir.join("cc-2.loop")).unwrap();
    let err = load_with_slots("loop", &dir).expect_err("a symlink loop is not a credential");
    let msg = err.to_string();
    assert!(msg.contains("cc-2.key"), "names the path: {msg}");
    assert!(
        msg.contains("cannot be read"),
        "reports the io error rather than inventing absence: {msg}"
    );
    assert!(!msg.contains("is missing"), "not absent: {msg}");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn the_credential_a_slot_presents_is_the_one_the_loader_validated() {
    // `slot_credential(account)` is what the transport presents in the
    // handshake. It has to be the SAME reading of the same files that config
    // load accepted — not a second parser with its own opinions — so what the
    // operator was told is valid and what the server is shown cannot differ.
    let dir = slot_dir("present", 2);
    let cfg = load_with_slots("present", &dir).expect("a complete pool loads");
    let cred = cfg
        .puppets
        .slot_credential("cc-2")
        .expect("provisioned")
        .expect("the loader accepted this credential at load, so it accepts it now");
    // The leaf is slot 2's certificate, byte for byte.
    let expected = rustls_pki_types::CertificateDer::pem_slice_iter(SLOT_PEM[1].as_bytes())
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(
        cred.leaf(),
        expected.as_ref(),
        "the presented leaf is the file's leaf"
    );
    assert_eq!(cred.certs().len(), 1);
    // A slot the pool does not have is not a credential, and an unprovisioned
    // pool has none at all.
    assert!(cfg.puppets.slot_credential("cc-9").is_none());
    assert!(PuppetsConfig::default().slot_credential("cc-1").is_none());
    // And a credential that went bad AFTER load is refused at connect with
    // the load-time diagnostic, not presented for the server to reject.
    std::fs::write(dir.join("cc-2.key"), SLOT_KEY_PEM[0]).unwrap(); // slot 1's key under slot 2's cert
    let err = cfg
        .puppets
        .slot_credential("cc-2")
        .unwrap()
        .expect_err("a crossed pair is refused");
    assert!(err.to_string().contains("are not a pair"), "{err}");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn one_certificate_filed_under_two_slots_is_refused() {
    // A pool that LOOKS complete and is not. Every pair here is individually
    // valid — same cert, same key, copied across both slots, which is what
    // provisioning by hand produces when a step is repeated rather than
    // redone. One fingerprint maps to one account (Ergo refuses to register a
    // known fingerprint to a second account, and SASL EXTERNAL requires
    // `authzid` == `authcid`), so exactly one of these slots could log in and
    // the rest would fail at connect, one registration at a time.
    let dir = slot_dir("dup", 2);
    std::fs::write(dir.join("cc-2.crt"), SLOT_PEM[0]).unwrap();
    std::fs::write(dir.join("cc-2.key"), SLOT_KEY_PEM[0]).unwrap();
    let err = load_with_slots("dup", &dir).expect_err("a shared certificate must refuse");
    let msg = err.to_string();
    assert!(
        matches!(&err, ConfigError::PuppetsDuplicateSlotCert(a, b) if a == "cc-1" && b == "cc-2"),
        "names BOTH slots, in pool order: {msg}"
    );
    assert!(
        msg.contains("own certificate") && msg.contains("NS CERT ADD"),
        "says how to fix it: {msg}"
    );
    // Distinct certificates in the same directory load, so it is the sharing
    // that is refused and not the pool.
    let dir = slot_dir("dup-ok", 2);
    assert!(
        load_with_slots("dup-ok", &dir).is_ok(),
        "distinct slots load"
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_provisioned_pool_on_a_cleartext_connection_is_refused() {
    // The credential IS a TLS client certificate, so a provisioned pool over
    // cleartext describes something that cannot happen. `[irc]` already
    // refuses the same contradiction for `tls_ca_file` (TrustWithoutTls).
    let dir = slot_dir("notls", 2);
    let p = tmp(
        "notls.toml",
        &format!(
            "[irc]\nserver = \"h:1\"\nnick = \"mu-gw\"\ntls = false\n\n[irc.puppets]\nmax = 2\nslot_certs_dir = \"{}\"\n",
            dir.display()
        ),
    );
    let err = load_irc(&p).expect_err("a provisioned pool needs TLS");
    let msg = err.to_string();
    assert!(
        matches!(err, ConfigError::PuppetsCertsWithoutTls),
        "the contradiction is named: {msg}"
    );
    assert!(
        msg.contains("tls = true") && msg.contains("unset"),
        "says how to fix it, both ways: {msg}"
    );
    // The refusal comes BEFORE any credential is read, the way `tls_trust`
    // refuses `TrustWithoutTls` ahead of opening the CA bundle. Pointing at a
    // directory that does not exist proves the ordering: if the cheap
    // contradiction were checked second, this would complain about the
    // directory instead.
    let p = tmp(
        "notls-nodir.toml",
        "[irc]\nserver = \"h:1\"\nnick = \"mu-gw\"\ntls = false\n\n[irc.puppets]\nslot_certs_dir = \"/nonexistent/slots\"\n",
    );
    assert!(
        matches!(load_irc(&p), Err(ConfigError::PuppetsCertsWithoutTls)),
        "the cheap contradiction is refused first"
    );
    // The same pool over TLS is fine — it is the combination that is refused.
    let ok = tmp(
        "notls-ok.toml",
        &format!(
            "[irc]\nserver = \"h:1\"\nnick = \"mu-gw\"\n\n[irc.puppets]\nmax = 2\nslot_certs_dir = \"{}\"\n",
            dir.display()
        ),
    );
    assert!(load_irc(&ok).is_ok(), "tls defaults on, so this loads");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_large_pool_is_the_operators_business_and_costs_nothing_to_load() {
    // There is no compiled ceiling on `max`, on purpose: the design says pool
    // size is config ("raising it is a config change, not a source change")
    // and the gateway host is exempted from the server's per-IP connection
    // limit, so a constant here would be exactly the source change the design
    // says is not needed.
    let p = tmp(
        "bigpool.toml",
        "[irc]\nserver = \"h:1\"\nnick = \"mu-gw\"\n\n[irc.puppets]\nmax = 100000\n",
    );
    assert_eq!(
        load_irc(&p).expect("a big pool is allowed").puppets.max,
        100_000,
        "the size an operator asks for is the size they get"
    );

    // Nor does an absurd `max` make `--check-config` walk the filesystem: the
    // credential loop returns at the FIRST slot whose files are not there, so
    // reaching slot n means n credentials really are on disk. Two provisioned
    // slots and a pool of 100000 stops at slot 3, naming it.
    let dir = slot_dir("bigpool", 2);
    let p = tmp(
        "bigpool-provisioned.toml",
        &format!(
            "[irc]\nserver = \"h:1\"\nnick = \"mu-gw\"\n\n[irc.puppets]\nmax = 100000\nslot_certs_dir = \"{}\"\n",
            dir.display()
        ),
    );
    let err = load_irc(&p).expect_err("slot 3 has no credential");
    let msg = err.to_string();
    assert!(
        msg.contains("cc-3.crt") && msg.contains("is missing"),
        "stops at the first unprovisioned slot: {msg}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn an_empty_slot_certs_dir_means_unprovisioned_not_missing() {
    // `tls_ca_file = ""` means "no CA file"; every path-valued field in this
    // config reads an empty string the same way. Without that, `""` becomes a
    // path, and the pool is reported as having a credential that is missing
    // rather than as never having been provisioned.
    let p = tmp(
        "emptycerts.toml",
        "[irc]\nserver = \"h:1\"\nnick = \"mu-gw\"\n\n[irc.puppets]\nslot_certs_dir = \"\"\n",
    );
    let cfg = load_irc(&p).expect("an empty path is not a provisioned pool");
    assert!(cfg.puppets.slot_certs_dir.is_none(), "unprovisioned");
    // And whitespace is not a path either.
    let p = tmp(
        "blankcerts.toml",
        "[irc]\nserver = \"h:1\"\nnick = \"mu-gw\"\n\n[irc.puppets]\nslot_certs_dir = \"   \"\n",
    );
    assert!(load_irc(&p)
        .expect("blank is not a path")
        .puppets
        .slot_certs_dir
        .is_none());
}

#[test]
fn a_sasl_password_in_the_puppets_table_is_still_refused_but_for_a_new_reason() {
    // The refusal stands — puppets authenticate by CERTIFICATE, so a password
    // would still never be presented — but its justification changed, and the
    // message has to point at the mechanism that replaced it.
    let p = tmp(
        "puppetsasl.toml",
        "[irc]\nserver = \"h:1\"\nnick = \"mu-gw\"\n\n[irc.puppets]\nsasl_user = \"cc-1\"\n",
    );
    let err = load_irc(&p).expect_err("a password key must be refused");
    let msg = err.to_string();
    assert!(
        msg.contains("client certificate"),
        "names the mechanism: {msg}"
    );
    assert!(
        msg.contains("slot_certs_dir"),
        "points at the replacement: {msg}"
    );
    assert!(
        !msg.contains("unauthenticated"),
        "the old justification is no longer true: {msg}"
    );
}

#[test]
fn a_notice_is_framed_under_the_same_rules_as_a_privmsg() {
    // The gateway says a diagnostic in a query as a NOTICE (an auto-responder
    // answering a private message would arrive as another query), and it
    // faces exactly the PRIVMSG gate, budget and splitting.
    let params = FrameParams {
        target: "alice",
        mesh_id: None,
        message_tags: false,
    };
    assert_eq!(
        frame_notice(&params, "hi").unwrap(),
        vec!["NOTICE alice :hi\r\n".to_string()]
    );
    let listed = FrameParams {
        target: "alice,bob",
        mesh_id: None,
        message_tags: false,
    };
    assert!(matches!(
        frame_notice(&listed, "hi"),
        Err(FramingError::InvalidTarget)
    ));
    assert!(matches!(
        frame_notice(&params, "a\rb"),
        Err(FramingError::ControlChar)
    ));
    let long = "z".repeat(2_000);
    let notices = frame_notice(&params, &long).unwrap();
    assert!(notices.iter().all(|l| l.len() <= LINE_BUDGET));
    assert!(notices.iter().all(|l| l.starts_with("NOTICE alice :")));
    // The pieces reassemble to the original, as a PRIVMSG's do. They are not
    // the SAME pieces: `NOTICE` is a byte shorter than `PRIVMSG`, so each
    // line spends one byte less on its prefix and carries one more of body —
    // every command gets the whole budget, rather than the smallest one's.
    let rejoined: String = notices
        .iter()
        .map(|l| {
            l.trim_end_matches("\r\n")
                .trim_end_matches(CONTINUATION_MARKER)
                .trim_start_matches("NOTICE alice :")
                .to_string()
        })
        .collect();
    assert_eq!(rejoined, long, "the pieces reassemble to the body");
    let privmsgs = frame_privmsg(&params, &long).unwrap();
    assert!(
        notices.last().unwrap().len() < privmsgs.last().unwrap().len()
            || notices.len() <= privmsgs.len(),
        "a notice spends less on its prefix, so it needs no more lines than a privmsg"
    );
}

/// RELAYMSG puts one more parameter on the line, the relayed nick, so it is
/// held to a target's rules: no space or control byte can turn it into a
/// second parameter or a second line. Long bodies split within the budget.
#[test]
fn a_relaymsg_line_keeps_to_its_parameters_and_the_budget() {
    let params = FrameParams {
        target: "#cc-abc",
        mesh_id: None,
        message_tags: false,
    };
    assert_eq!(
        frame_relaymsg(&params, "cc-x/mu", "hi").unwrap(),
        vec!["RELAYMSG #cc-abc cc-x/mu :hi\r\n".to_string()]
    );
    assert!(frame_relaymsg(&params, "cc-x/mu QUIT", "hi").is_err());
    assert!(frame_relaymsg(&params, "cc-x\r\n/mu", "hi").is_err());
    for line in frame_relaymsg(&params, "cc-x/mu", &"y".repeat(2000)).unwrap() {
        assert!(line.len() <= LINE_BUDGET, "{}", line.len());
        assert!(line.starts_with("RELAYMSG #cc-abc cc-x/mu :"));
    }
}
